use crate::points::*;
use anyhow::{Context, Result, bail};
use std::collections::HashSet;

/// 节点 namespace 字段形态：非空 URI、不含 #、不是纯数字索引。
fn validate_node_namespace(kind: &str, id: &str, namespace: Option<&str>) -> Result<()> {
    let Some(uri) = namespace else {
        return Ok(());
    };
    if uri.trim().is_empty() {
        bail!("{id}: {kind} namespace 不能为空");
    }
    if uri != uri.trim() {
        bail!("{id}: {kind} namespace 不能包含首尾空白");
    }
    if uri.chars().any(char::is_whitespace) {
        bail!("{id}: {kind} namespace 不能包含空白: {uri:?}");
    }
    if uri.contains('#') {
        bail!("{id}: {kind} namespace 不能包含 #: {uri}");
    }
    if uri.chars().all(|ch| ch.is_ascii_digit()) {
        bail!("{id}: {kind} namespace 必须填 URI，不能是索引: {uri}");
    }
    Ok(())
}

/// 校验字段是否是 UA NodeId 文本（如 `i=58`、`ns=1;i=1000`）。
fn looks_like_node_id(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || text.chars().any(char::is_whitespace) {
        return false;
    }
    ["i=", "ns=", "s=", "g=", "b="]
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

/// OPC UA 文本属性最终会构造 `UA_String` / `QualifiedName`，内嵌 NUL 会导致
/// 构造失败甚至 panic，因此配置校验阶段统一拒绝。
pub(crate) fn reject_nul_text(id: &str, field: &str, value: &str) -> Result<()> {
    if value.contains('\0') {
        bail!("{id}: {field} 不能包含 NUL 字符");
    }
    Ok(())
}

/// 类型定义（ObjectType / VariableType）通用字段校验。
fn validate_type_definition_common(
    kind: &str,
    id: &str,
    namespace: Option<&str>,
    browse_name: &str,
    display_name: &str,
    description: Option<&str>,
) -> Result<()> {
    if id.trim().is_empty() {
        bail!("{kind} ID 不能为空");
    }
    reject_nul_text(id, &format!("{kind} browse_name"), browse_name)?;
    reject_nul_text(id, &format!("{kind} display_name"), display_name)?;
    if display_name.trim().is_empty() {
        bail!("{id}: {kind} display_name 不能为空");
    }
    if display_name.chars().count() > 100 {
        bail!("{id}: {kind} display_name 超过 100 字符");
    }
    if browse_name.trim().is_empty() {
        bail!("{id}: {kind} browse_name 不能为空白");
    }
    if let Some(description) = description {
        let trimmed = description.trim();
        if trimmed.is_empty() {
            bail!("{id}: {kind} description 不能为空白");
        }
        if trimmed.chars().count() > 200 {
            bail!("{id}: {kind} description 超过 200 字符");
        }
        reject_nul_text(id, &format!("{kind} description"), description)?;
    }
    validate_node_namespace(kind, id, namespace)
}

/// `super_type` 可以是 NodeId 文本，或同一种类的已定义类型 ID。
fn validate_super_type(
    kind: &str,
    id: &str,
    super_type: &str,
    known_ids: &HashSet<&str>,
) -> Result<()> {
    if super_type.trim().is_empty() {
        bail!("{id}: {kind} 的 super_type 不能为空白");
    }
    if looks_like_node_id(super_type) {
        return Ok(());
    }
    if known_ids.contains(super_type) {
        if super_type == id {
            bail!("{id}: {kind} 的 super_type 不能指向自身");
        }
        return Ok(());
    }
    bail!("{id}: {kind} 的 super_type 必须是 NodeId 文本或已定义的同类类型 ID（现为 {super_type}）")
}

/// 成员变量声明校验（类型定义内嵌）；支持内置标量/数组、配置内枚举与配置内结构类型。
fn validate_type_members(
    kind: &str,
    id: &str,
    members: &[crate::TypeMemberConfig],
    enums: &[crate::EnumConfig],
    struct_types: &[crate::StructTypeConfig],
) -> Result<()> {
    let enum_ids: HashSet<&str> = enums.iter().map(|item| item.id.as_str()).collect();
    let mut names = HashSet::new();
    for member in members {
        reject_nul_text(id, &format!("{kind} 成员 browse_name"), &member.browse_name)?;
        reject_nul_text(
            id,
            &format!("{kind} 成员 display_name"),
            member.display_name(),
        )?;
        if member.browse_name.trim().is_empty() {
            bail!("{id}: {kind} 成员 browse_name 不能为空");
        }
        if !names.insert(member.browse_name.as_str()) {
            bail!("{id}: {kind} 成员 BrowseName 重复: {}", member.browse_name);
        }
        if member.display_name().trim().is_empty() {
            bail!(
                "{id}: {kind} 成员 {} display_name 不能为空白",
                member.browse_name
            );
        }
        if member.data_type == PointDataType::Struct {
            bail!(
                "{id}: {kind} 成员 {} 的 data_type 不支持 struct（请使用 structure 并配置 struct_type）",
                member.browse_name
            );
        }
        match member.data_type {
            PointDataType::Enum => {
                if member.struct_type.is_some() {
                    bail!(
                        "{id}: {kind} 成员 {} 只有 data_type = \"structure\" 才能配置 struct_type",
                        member.browse_name
                    );
                }
                let Some(enum_name) = member.enum_type.as_deref() else {
                    bail!(
                        "{id}: {kind} 成员 {} 设置 data_type = \"enum\" 时必须配置 enum_type",
                        member.browse_name
                    );
                };
                if enum_name.trim().is_empty() {
                    bail!(
                        "{id}: {kind} 成员 {} 的 enum_type 不能为空白",
                        member.browse_name
                    );
                }
                if !enum_ids.contains(enum_name) {
                    bail!(
                        "{id}: {kind} 成员 {} 引用了不存在的枚举类型: {enum_name}",
                        member.browse_name
                    );
                }
            }
            PointDataType::Structure => {
                if member.enum_type.is_some() {
                    bail!(
                        "{id}: {kind} 成员 {} 只有 data_type = \"enum\" 才能配置 enum_type",
                        member.browse_name
                    );
                }
                let Some(struct_name) = member.struct_type.as_deref() else {
                    bail!(
                        "{id}: {kind} 成员 {} 设置 data_type = \"structure\" 时必须配置 struct_type",
                        member.browse_name
                    );
                };
                if struct_name.trim().is_empty() {
                    bail!(
                        "{id}: {kind} 成员 {} 的 struct_type 不能为空白",
                        member.browse_name
                    );
                }
                if !struct_types.iter().any(|item| item.id == struct_name) {
                    bail!(
                        "{id}: {kind} 成员 {} 引用了不存在的结构类型: {struct_name}",
                        member.browse_name
                    );
                }
            }
            _ => {
                if member.enum_type.is_some() {
                    bail!(
                        "{id}: {kind} 成员 {} 只有 data_type = \"enum\" 才能配置 enum_type",
                        member.browse_name
                    );
                }
                if member.struct_type.is_some() {
                    bail!(
                        "{id}: {kind} 成员 {} 只有 data_type = \"structure\" 才能配置 struct_type",
                        member.browse_name
                    );
                }
            }
        }
        if let Some(description) = member.description.as_deref() {
            let trimmed = description.trim();
            if trimmed.is_empty() {
                bail!(
                    "{id}: {kind} 成员 {} description 不能为空白",
                    member.browse_name
                );
            }
            if trimmed.chars().count() > 200 {
                bail!(
                    "{id}: {kind} 成员 {} description 超过 200 字符",
                    member.browse_name
                );
            }
            reject_nul_text(id, &format!("{kind} 成员 description"), description)?;
        }
        if let Some(unit) = member.engineering_unit.as_deref() {
            reject_nul_text(id, &format!("{kind} 成员 engineering_unit"), unit)?;
            let trimmed = unit.trim();
            if trimmed.is_empty() {
                bail!(
                    "{id}: {kind} 成员 {} engineering_unit 不能为空白",
                    member.browse_name
                );
            }
            if trimmed.chars().count() > 32 {
                bail!(
                    "{id}: {kind} 成员 {} engineering_unit 超过 32 字符",
                    member.browse_name
                );
            }
        }
        if let Some(unit_id) = member.engineering_unit_id {
            if member.engineering_unit.is_none() {
                bail!(
                    "{id}: {kind} 成员 {} engineering_unit_id 必须与 engineering_unit 一起配置",
                    member.browse_name
                );
            }
            if unit_id < 0 {
                bail!(
                    "{id}: {kind} 成员 {} engineering_unit_id 不能为负数",
                    member.browse_name
                );
            }
        }
        validate_member_initial_value(kind, id, member, enums, struct_types)?;
    }
    Ok(())
}

/// 校验类型成员的可选初始值，类型规则与点位初始值一致（枚举走 `resolve_value`）。
fn validate_member_initial_value(
    kind: &str,
    id: &str,
    member: &crate::TypeMemberConfig,
    enums: &[crate::EnumConfig],
    struct_types: &[crate::StructTypeConfig],
) -> Result<()> {
    let Some(value) = member.initial_value.as_ref() else {
        return Ok(());
    };
    let context = || format!("{id}: {kind} 成员 {} 的 initial_value", member.browse_name);
    match member.data_type {
        PointDataType::Boolean => {
            if value.as_bool().is_none() {
                bail!("{}: Boolean 初始值必须为 true/false", context());
            }
        }
        PointDataType::Int32 => {
            let Some(number) = value.as_integer() else {
                bail!("{}: Int32 初始值必须为整数", context());
            };
            i32::try_from(number)
                .with_context(|| format!("{}: Int32 初始值超出范围", context()))?;
        }
        PointDataType::Int64 => {
            if value.as_integer().is_none() {
                bail!("{}: Int64 初始值必须为整数", context());
            }
        }
        PointDataType::Double => {
            let Some(number) = value
                .as_float()
                .or_else(|| value.as_integer().map(|number| number as f64))
            else {
                bail!("{}: Double 初始值必须为数字", context());
            };
            if !number.is_finite() {
                bail!("{}: Double 初始值不能是 NaN/Infinity", context());
            }
        }
        PointDataType::String => {
            let Some(text) = value.as_str() else {
                bail!("{}: String 初始值必须为字符串", context());
            };
            if text.contains('\0') {
                bail!("{}: String 初始值不能包含 NUL 字符", context());
            }
        }
        PointDataType::DoubleArray => {
            let Some(items) = value.as_array() else {
                bail!("{}: DoubleArray 初始值必须为数组", context());
            };
            for item in items {
                let Some(number) = item
                    .as_float()
                    .or_else(|| item.as_integer().map(|number| number as f64))
                else {
                    bail!("{}: DoubleArray 元素必须是数字", context());
                };
                if !number.is_finite() {
                    bail!("{}: DoubleArray 元素不能是 NaN/Infinity", context());
                }
            }
        }
        PointDataType::Int32Array => {
            let Some(items) = value.as_array() else {
                bail!("{}: Int32Array 初始值必须为数组", context());
            };
            for item in items {
                let Some(number) = item.as_integer() else {
                    bail!("{}: Int32Array 元素必须是整数", context());
                };
                i32::try_from(number)
                    .with_context(|| format!("{}: Int32Array 元素超出范围", context()))?;
            }
        }
        PointDataType::Enum => {
            let enum_type = member
                .enum_type
                .as_deref()
                .with_context(|| format!("{}: 枚举成员缺少 enum_type", context()))?;
            let enum_config = enums
                .iter()
                .find(|item| item.id == enum_type)
                .with_context(|| format!("{}: 找不到枚举类型 {enum_type}", context()))?;
            enum_config
                .resolve_value(value)
                .map_err(|error| anyhow::anyhow!("{}: {error}", context()))?;
        }
        PointDataType::Structure => {
            let struct_name = member
                .struct_type
                .as_deref()
                .with_context(|| format!("{}: 结构成员缺少 struct_type", context()))?;
            let struct_type = struct_types
                .iter()
                .find(|item| item.id == struct_name)
                .with_context(|| format!("{}: 找不到结构类型 {struct_name}", context()))?;
            validate_structure_table(value, struct_type, enums, struct_types)
                .map_err(|error| anyhow::anyhow!("{}: {error}", context()))?;
        }
        PointDataType::Struct => {
            bail!("{}: struct 成员不支持 initial_value", context());
        }
    }
    Ok(())
}

/// `super_type` 链不能成环；StructType 的父引用同时支持配置内类型 ID 与按标识符映射的
/// 字符串 NodeId，环检测按同一映射归一化后再沿父类型链遍历。
fn validate_struct_type_super_type_cycles(config: &PointsConfig) -> Result<()> {
    let types = &config.struct_types;
    for item in types {
        let mut seen = HashSet::new();
        let mut current = Some(item.id.as_str());
        while let Some(value) = current {
            if !seen.insert(value) {
                bail!("{}: StructType 的 super_type 存在循环依赖", item.id);
            }
            current = types
                .iter()
                .find(|candidate| candidate.id == value)
                .and_then(|candidate| candidate.super_type.as_deref())
                .and_then(|super_type| {
                    config
                        .struct_type_by_reference(super_type)
                        .map(|parent| parent.id.as_str())
                });
        }
    }
    Ok(())
}

/// `super_type` 链不能成环；ObjectType 的父引用同时支持配置内类型 ID 与按标识符映射的
/// 字符串 NodeId，环检测按同一映射归一化后再沿父类型链遍历。
fn validate_object_type_super_type_cycles(config: &PointsConfig) -> Result<()> {
    let types = &config.object_types;
    for item in types {
        let mut seen = HashSet::new();
        let mut current = Some(item.id.as_str());
        while let Some(value) = current {
            if !seen.insert(value) {
                bail!("{}: ObjectType 的 super_type 存在循环依赖", item.id);
            }
            current = types
                .iter()
                .find(|candidate| candidate.id == value)
                .and_then(|candidate| candidate.super_type.as_deref())
                .and_then(|super_type| {
                    config
                        .object_type_by_reference(super_type)
                        .map(|parent| parent.id.as_str())
                });
        }
    }
    Ok(())
}

/// `super_type` 链不能成环；EventType 的父引用同时支持配置内类型 ID 与按标识符映射的
/// 字符串 NodeId，环检测按同一映射归一化后再沿父类型链遍历。
fn validate_event_type_super_type_cycles(config: &PointsConfig) -> Result<()> {
    let types = &config.event_types;
    for item in types {
        let mut seen = HashSet::new();
        let mut current = Some(item.id.as_str());
        while let Some(value) = current {
            if !seen.insert(value) {
                bail!("{}: EventType 的 super_type 存在循环依赖", item.id);
            }
            current = types
                .iter()
                .find(|candidate| candidate.id == value)
                .and_then(|candidate| candidate.super_type.as_deref())
                .and_then(|super_type| {
                    config
                        .event_type_by_reference(super_type)
                        .map(|parent| parent.id.as_str())
                });
        }
    }
    Ok(())
}

/// `super_type` 链不能成环；VariableType 的父引用同时支持配置内类型 ID 与按标识符映射的
/// 字符串 NodeId，环检测按同一映射归一化后再沿父类型链遍历。
fn validate_variable_type_super_type_cycles(config: &PointsConfig) -> Result<()> {
    let types = &config.variable_types;
    for item in types {
        let mut seen = HashSet::new();
        let mut current = Some(item.id.as_str());
        while let Some(value) = current {
            if !seen.insert(value) {
                bail!("{}: VariableType 的 super_type 存在循环依赖", item.id);
            }
            current = types
                .iter()
                .find(|candidate| candidate.id == value)
                .and_then(|candidate| candidate.super_type.as_deref())
                .and_then(|super_type| {
                    config
                        .variable_type_by_reference(super_type)
                        .map(|parent| parent.id.as_str())
                });
        }
    }
    Ok(())
}

/// `type_definition` 要么是 NodeId 文本，要么引用已配置的类型 ID。
fn validate_type_reference(
    kind: &str,
    owner_id: &str,
    type_definition: &str,
    known_ids: &HashSet<&str>,
) -> Result<()> {
    if type_definition.trim().is_empty() {
        bail!("{owner_id}: {kind} 的 type_definition 不能为空白");
    }
    if looks_like_node_id(type_definition) || known_ids.contains(type_definition) {
        return Ok(());
    }
    bail!(
        "{owner_id}: {kind} 的 type_definition 引用了不存在的类型 {type_definition}（需为 NodeId 文本或已定义的类型 ID）"
    )
}

/// 配置级 Structure DataType 定义校验。
fn validate_struct_types<'a>(config: &'a PointsConfig, ids: &mut HashSet<&'a str>) -> Result<()> {
    let struct_type_ids: HashSet<&str> = config
        .struct_types
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    for struct_type in &config.struct_types {
        validate_type_definition_common(
            "StructType",
            &struct_type.id,
            struct_type.namespace.as_deref(),
            struct_type.browse_name(),
            &struct_type.display_name,
            struct_type.description.as_deref(),
        )?;
        if !ids.insert(struct_type.id.as_str()) {
            bail!("节点 ID 重复: {}", struct_type.id);
        }
        if let Some(super_type) = struct_type.super_type.as_deref() {
            validate_super_type("StructType", &struct_type.id, super_type, &struct_type_ids)?;
            if config
                .struct_type_by_reference(super_type)
                .is_some_and(|parent| parent.id == struct_type.id)
            {
                bail!("{}: StructType 的 super_type 不能指向自身", struct_type.id);
            }
        }
        if struct_type.fields.is_empty() {
            bail!("{}: StructType fields 不能为空", struct_type.id);
        }
        if struct_type.fields.len() > 64 {
            bail!("{}: StructType 字段过多（最多 64 个）", struct_type.id);
        }
        let mut names = HashSet::new();
        for field in &struct_type.fields {
            reject_nul_text(&struct_type.id, "StructType 字段 name", &field.name)?;
            if field.name.trim().is_empty() {
                bail!("{}: StructType 字段 name 不能为空", struct_type.id);
            }
            if !names.insert(field.name.as_str()) {
                bail!("{}: StructType 字段名重复: {}", struct_type.id, field.name);
            }
            if let Some(value_rank) = field.value_rank {
                if !matches!(value_rank, -1 | 1) {
                    bail!(
                        "{}: StructType 字段 {} 的 value_rank 仅支持 -1 或 1（当前 {value_rank}）",
                        struct_type.id,
                        field.name
                    );
                }
                if field.data_type != PointDataType::Structure {
                    bail!(
                        "{}: StructType 字段 {} 只有 data_type = \"structure\" 才能配置 value_rank",
                        struct_type.id,
                        field.name
                    );
                }
            }
            match (
                field.data_type,
                field.enum_type.as_deref(),
                field.struct_type.as_deref(),
            ) {
                (
                    PointDataType::Boolean
                    | PointDataType::Int32
                    | PointDataType::Int64
                    | PointDataType::Double
                    | PointDataType::String
                    | PointDataType::DoubleArray
                    | PointDataType::Int32Array,
                    None,
                    None,
                ) => {}
                (PointDataType::Enum, Some(enum_name), None) => {
                    if enum_name.trim().is_empty() {
                        bail!(
                            "{}: StructType 字段 {} 的 enum_type 不能为空白",
                            struct_type.id,
                            field.name
                        );
                    }
                    if !config.enums.iter().any(|item| item.id == enum_name) {
                        bail!(
                            "{}: StructType 字段 {} 引用了不存在的枚举类型: {enum_name}",
                            struct_type.id,
                            field.name
                        );
                    }
                }
                (PointDataType::Enum, None, _) => {
                    bail!(
                        "{}: StructType 字段 {} 设置 data_type = \"enum\" 时必须配置 enum_type",
                        struct_type.id,
                        field.name
                    );
                }
                (PointDataType::Enum, Some(_), Some(_)) => {
                    bail!(
                        "{}: StructType 字段 {} 的 enum 字段不能配置 struct_type",
                        struct_type.id,
                        field.name
                    );
                }
                (PointDataType::Structure, Some(_), _) => {
                    bail!(
                        "{}: StructType 字段 {} 的 structure 字段不能配置 enum_type",
                        struct_type.id,
                        field.name
                    );
                }
                (PointDataType::Structure, None, Some(struct_name)) => {
                    if struct_name.trim().is_empty() {
                        bail!(
                            "{}: StructType 字段 {} 的 struct_type 不能为空白",
                            struct_type.id,
                            field.name
                        );
                    }
                    if !struct_type_ids.contains(struct_name) {
                        bail!(
                            "{}: StructType 字段 {} 引用了不存在的结构类型: {struct_name}",
                            struct_type.id,
                            field.name
                        );
                    }
                }
                (PointDataType::Structure, None, None) => {
                    bail!(
                        "{}: StructType 字段 {} 设置 data_type = \"structure\" 时必须配置 struct_type",
                        struct_type.id,
                        field.name
                    );
                }
                (_, Some(_), _) => {
                    bail!(
                        "{}: StructType 字段 {} 只有 data_type = \"enum\" 才能配置 enum_type",
                        struct_type.id,
                        field.name
                    );
                }
                (_, _, Some(_)) => {
                    bail!(
                        "{}: StructType 字段 {} 只有 data_type = \"structure\" 才能配置 struct_type",
                        struct_type.id,
                        field.name
                    );
                }
                _ => {
                    bail!(
                        "{}: StructType 字段 {} 仅支持内置标量/数组或 enum，以及 structure（boolean/int32/int64/double/string/double_array/int32_array/enum/structure；structure 字段可配 value_rank = 1 表示结构数组）",
                        struct_type.id,
                        field.name
                    );
                }
            }
            if let Some(description) = field.description.as_deref() {
                let trimmed = description.trim();
                if trimmed.is_empty() {
                    bail!(
                        "{}: StructType 字段 {} description 不能为空白",
                        struct_type.id,
                        field.name
                    );
                }
                if trimmed.chars().count() > 200 {
                    bail!(
                        "{}: StructType 字段 {} description 超过 200 字符",
                        struct_type.id,
                        field.name
                    );
                }
                reject_nul_text(&struct_type.id, "StructType 字段 description", description)?;
            }
        }
    }
    let mut visiting = HashSet::new();
    let mut visited = HashSet::new();
    for struct_type in &config.struct_types {
        validate_struct_nesting_cycle(&struct_type.id, config, &mut visiting, &mut visited)?;
    }
    Ok(())
}

fn validate_struct_nesting_cycle<'a>(
    id: &'a str,
    config: &'a PointsConfig,
    visiting: &mut HashSet<&'a str>,
    visited: &mut HashSet<&'a str>,
) -> Result<()> {
    if visited.contains(id) {
        return Ok(());
    }
    if !visiting.insert(id) {
        bail!("{id}: StructType 嵌套结构字段存在循环引用");
    }
    if let Some(struct_type) = config.struct_types.iter().find(|item| item.id == id) {
        for field in &struct_type.fields {
            if let Some(nested) = field.struct_type.as_deref()
                && config.struct_types.iter().any(|item| item.id == nested)
            {
                validate_struct_nesting_cycle(nested, config, visiting, visited)?;
            }
        }
    }
    visiting.remove(id);
    visited.insert(id);
    Ok(())
}

/// Structure 点位初始值：TOML 表，必须与类型字段一一对应且类型匹配。
fn validate_structure_initial_value(
    point: &PointConfig,
    struct_type: &crate::StructTypeConfig,
    enums: &[crate::EnumConfig],
    struct_types: &[crate::StructTypeConfig],
) -> Result<(), String> {
    let value = point.initial_value.as_ref().ok_or("缺少 initial_value")?;
    validate_structure_table(value, struct_type, enums, struct_types)
}

/// 校验结构值 TOML 表与结构类型字段的一一对应关系与类型。
fn validate_structure_table(
    value: &toml::Value,
    struct_type: &crate::StructTypeConfig,
    enums: &[crate::EnumConfig],
    struct_types: &[crate::StructTypeConfig],
) -> Result<(), String> {
    let table = value
        .as_table()
        .ok_or("Structure 初始值必须是 TOML 表（字段名 = 值）")?;
    for field in &struct_type.fields {
        let Some(raw) = table.get(&field.name) else {
            if field.optional {
                continue;
            }
            return Err(format!("缺少结构字段 {} 的初始值", field.name));
        };
        match field.data_type {
            PointDataType::Boolean => {
                if raw.as_bool().is_none() {
                    return Err(format!("结构字段 {} 必须是 true/false", field.name));
                }
            }
            PointDataType::Int32 => {
                let number = raw
                    .as_integer()
                    .ok_or_else(|| format!("结构字段 {} 必须是整数", field.name))?;
                i32::try_from(number)
                    .map_err(|_| format!("结构字段 {} 超出 Int32 范围", field.name))?;
            }
            PointDataType::Int64 => {
                if raw.as_integer().is_none() {
                    return Err(format!("结构字段 {} 必须是整数", field.name));
                }
            }
            PointDataType::Double => {
                let number = raw
                    .as_float()
                    .or_else(|| raw.as_integer().map(|n| n as f64))
                    .ok_or_else(|| format!("结构字段 {} 必须是数字", field.name))?;
                if !number.is_finite() {
                    return Err(format!("结构字段 {} 必须是有限数", field.name));
                }
            }
            PointDataType::String => {
                let Some(text) = raw.as_str() else {
                    return Err(format!("结构字段 {} 必须是字符串", field.name));
                };
                if text.contains('\0') {
                    return Err(format!("结构字段 {} 不能包含 NUL 字符", field.name));
                }
            }
            PointDataType::DoubleArray => {
                let Some(items) = raw.as_array() else {
                    return Err(format!("结构字段 {} 必须是数字数组", field.name));
                };
                for item in items {
                    let Some(number) = item
                        .as_float()
                        .or_else(|| item.as_integer().map(|number| number as f64))
                    else {
                        return Err(format!("结构字段 {} 的元素必须是数字", field.name));
                    };
                    if !number.is_finite() {
                        return Err(format!("结构字段 {} 的元素必须是有限数", field.name));
                    }
                }
            }
            PointDataType::Int32Array => {
                let Some(items) = raw.as_array() else {
                    return Err(format!("结构字段 {} 必须是整数数组", field.name));
                };
                for item in items {
                    let Some(number) = item.as_integer() else {
                        return Err(format!("结构字段 {} 的元素必须是整数", field.name));
                    };
                    i32::try_from(number)
                        .map_err(|_| format!("结构字段 {} 的元素超出 Int32 范围", field.name))?;
                }
            }
            PointDataType::Enum => {
                let enum_name = field
                    .enum_type
                    .as_deref()
                    .ok_or_else(|| format!("结构字段 {} 缺少 enum_type", field.name))?;
                let enum_config =
                    enums
                        .iter()
                        .find(|item| item.id == enum_name)
                        .ok_or_else(|| {
                            format!("结构字段 {} 引用了不存在的枚举类型 {enum_name}", field.name)
                        })?;
                enum_config.resolve_value(raw)?;
            }
            PointDataType::Structure => {
                let nested_name = field
                    .struct_type
                    .as_deref()
                    .ok_or_else(|| format!("结构字段 {} 缺少 struct_type", field.name))?;
                let nested_type = struct_types
                    .iter()
                    .find(|item| item.id == nested_name)
                    .ok_or_else(|| {
                        format!(
                            "结构字段 {} 引用了不存在的结构类型 {nested_name}",
                            field.name
                        )
                    })?;
                if field.value_rank == Some(1) {
                    let items = raw.as_array().ok_or_else(|| {
                        format!("结构字段 {} 必须是结构数组（TOML 表数组）", field.name)
                    })?;
                    for (index, item) in items.iter().enumerate() {
                        validate_structure_table(item, nested_type, enums, struct_types).map_err(
                            |error| {
                                format!("结构字段 {} 第 {index} 个元素无效: {error}", field.name)
                            },
                        )?;
                    }
                } else {
                    validate_structure_table(raw, nested_type, enums, struct_types)
                        .map_err(|error| format!("结构字段 {} 无效: {error}", field.name))?;
                }
            }
            _ => unreachable!("结构字段类型已在定义校验中限制"),
        }
    }
    for key in table.keys() {
        if !struct_type.fields.iter().any(|field| &field.name == key) {
            return Err(format!("未知结构字段 {key}"));
        }
    }
    Ok(())
}

/// 校验点位/数据源级陈旧阈值：缺省允许，显式配置时必须是 1ms～7 天。
pub(crate) fn validate_stale_after_ms(
    point_id: &str,
    field: &str,
    value: Option<u64>,
) -> Result<()> {
    let Some(ms) = value else {
        return Ok(());
    };
    if ms == 0 {
        bail!("{point_id}: {field} 必须大于 0");
    }
    if ms > crate::MAX_STALE_AFTER_MS {
        bail!(
            "{point_id}: {field} 不能超过 {}ms（7 天，现为 {ms}）",
            crate::MAX_STALE_AFTER_MS
        );
    }
    Ok(())
}

/// IoType 兼容矩阵的提示文本（仅用于错误信息）。
fn io_type_allowed_types(io_type: PointIoType) -> &'static str {
    match io_type {
        PointIoType::Ai | PointIoType::Ao => "double / int32 / int64 / double_array / int32_array",
        PointIoType::Di | PointIoType::Do => "boolean / int32 / int64 / int32_array / enum",
    }
}

/// 校验工程量程：有限数值且 `low <= high`，仅数值标量有效。
fn validate_engineering_range(
    point_id: &str,
    field: &str,
    range: crate::domain::EngineeringRange,
    data_type: PointDataType,
) -> Result<()> {
    if !range.is_valid() {
        bail!("{point_id}: {field} 参数无效（要求有限数值且 low <= high）");
    }
    if !data_type.is_numeric_scalar() {
        bail!("{point_id}: {field} 当前只支持 Double / Int32 / Int64 类型");
    }
    Ok(())
}

/// 校验写入限制：有限数值且 `min <= max`，仅数值标量有效；整数类型的上下限必须落在精确范围内。
///
/// 旧 `limits` 迁移后复用本校验，错误文案保持 `limits ...` 以便旧测试与用户日志对照。
fn validate_write_limits(
    point_id: &str,
    field: &str,
    limits: crate::domain::WriteLimits,
    data_type: PointDataType,
) -> Result<()> {
    if !limits.is_valid() {
        bail!("{point_id}: {field} 参数无效");
    }
    match data_type {
        PointDataType::Double => Ok(()),
        PointDataType::Int32 => {
            if limits.min.fract() != 0.0 || limits.max.fract() != 0.0 {
                bail!("{point_id}: int32 点位的 {field} 必须是整数");
            }
            if limits.min < f64::from(i32::MIN) || limits.max > f64::from(i32::MAX) {
                bail!("{point_id}: {field} 超出 Int32 范围");
            }
            Ok(())
        }
        PointDataType::Int64 => {
            // f64 只能精确表示 ±2^53 以内的整数；超出时无法可靠比较。
            const MAX_SAFE: f64 = 9_007_199_254_740_992.0;
            if limits.min.fract() != 0.0 || limits.max.fract() != 0.0 {
                bail!("{point_id}: int64 点位的 {field} 必须是整数");
            }
            if limits.min < -MAX_SAFE || limits.max > MAX_SAFE {
                bail!("{point_id}: int64 {field} 超出 ±2^53 精确范围");
            }
            Ok(())
        }
        _ => bail!("{point_id}: {field} 当前只支持 Double / Int32 / Int64 类型"),
    }
}

pub fn validate_points(config: &PointsConfig) -> Result<()> {
    if config.history.capacity == 0 {
        bail!("history.capacity 必须大于 0");
    }
    if config.history.capacity > crate::MAX_HISTORY_CAPACITY {
        bail!(
            "history.capacity 不能超过 {}（现为 {}）",
            crate::MAX_HISTORY_CAPACITY,
            config.history.capacity
        );
    }
    if config.history.retention_secs == Some(0) {
        bail!("history.retention_secs 必须大于 0，或省略表示不按时间淘汰");
    }
    if config.history.sample_interval_ms == Some(0) {
        bail!("history.sample_interval_ms 必须大于 0，或省略表示记录每次更新");
    }
    if config
        .history
        .sqlite_path
        .as_deref()
        .is_some_and(|path| path.trim().is_empty())
    {
        bail!("history.sqlite_path 不能为空白；省略表示只使用内存");
    }

    let mut ids = HashSet::new();
    let mut object_ids = HashSet::new();
    let mut dtsp_ids = HashSet::new();

    // 配置级类型定义：与对象/点位/方法/视图/枚举共用节点 ID 空间。
    let object_type_ids: HashSet<&str> = config
        .object_types
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    let variable_type_ids: HashSet<&str> = config
        .variable_types
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    for object_type in &config.object_types {
        validate_type_definition_common(
            "ObjectType",
            &object_type.id,
            object_type.namespace.as_deref(),
            object_type.browse_name(),
            &object_type.display_name,
            object_type.description.as_deref(),
        )?;
        if !ids.insert(object_type.id.as_str()) {
            bail!("节点 ID 重复: {}", object_type.id);
        }
        if let Some(super_type) = object_type.super_type.as_deref() {
            validate_super_type("ObjectType", &object_type.id, super_type, &object_type_ids)?;
            if config
                .object_type_by_reference(super_type)
                .is_some_and(|parent| parent.id == object_type.id)
            {
                bail!("{}: ObjectType 的 super_type 不能指向自身", object_type.id);
            }
        }
        validate_type_members(
            "ObjectType",
            &object_type.id,
            &object_type.members,
            &config.enums,
            &config.struct_types,
        )?;
    }
    validate_object_type_super_type_cycles(config)?;
    for variable_type in &config.variable_types {
        validate_type_definition_common(
            "VariableType",
            &variable_type.id,
            variable_type.namespace.as_deref(),
            variable_type.browse_name(),
            &variable_type.display_name,
            variable_type.description.as_deref(),
        )?;
        if !ids.insert(variable_type.id.as_str()) {
            bail!("节点 ID 重复: {}", variable_type.id);
        }
        if let Some(super_type) = variable_type.super_type.as_deref() {
            validate_super_type(
                "VariableType",
                &variable_type.id,
                super_type,
                &variable_type_ids,
            )?;
            if config
                .variable_type_by_reference(super_type)
                .is_some_and(|parent| parent.id == variable_type.id)
            {
                bail!(
                    "{}: VariableType 的 super_type 不能指向自身",
                    variable_type.id
                );
            }
        }
        match variable_type.data_type {
            Some(PointDataType::Struct) => {
                bail!(
                    "{}: VariableType 的 data_type 不支持 struct（请使用 structure）",
                    variable_type.id
                );
            }
            Some(PointDataType::Enum) => {
                if variable_type.struct_type.is_some() {
                    bail!(
                        "{}: VariableType 只有 data_type = \"structure\" 才能配置 struct_type",
                        variable_type.id
                    );
                }
                let Some(enum_name) = variable_type.enum_type.as_deref() else {
                    bail!(
                        "{}: VariableType 设置 data_type = \"enum\" 时必须配置 enum_type",
                        variable_type.id
                    );
                };
                if enum_name.trim().is_empty() {
                    bail!("{}: VariableType 的 enum_type 不能为空白", variable_type.id);
                }
                if !config.enums.iter().any(|item| item.id == enum_name) {
                    bail!(
                        "{}: VariableType 引用了不存在的枚举类型: {enum_name}",
                        variable_type.id
                    );
                }
            }
            Some(PointDataType::Structure) => {
                if variable_type.enum_type.is_some() {
                    bail!(
                        "{}: VariableType 只有 data_type = \"enum\" 才能配置 enum_type",
                        variable_type.id
                    );
                }
                let Some(struct_name) = variable_type.struct_type.as_deref() else {
                    bail!(
                        "{}: VariableType 设置 data_type = \"structure\" 时必须配置 struct_type",
                        variable_type.id
                    );
                };
                if struct_name.trim().is_empty() {
                    bail!(
                        "{}: VariableType 的 struct_type 不能为空白",
                        variable_type.id
                    );
                }
                if !config
                    .struct_types
                    .iter()
                    .any(|item| item.id == struct_name)
                {
                    bail!(
                        "{}: VariableType 引用了不存在的结构类型: {struct_name}",
                        variable_type.id
                    );
                }
            }
            _ => {
                if variable_type.enum_type.is_some() {
                    bail!(
                        "{}: VariableType 只有 data_type = \"enum\" 才能配置 enum_type",
                        variable_type.id
                    );
                }
                if variable_type.struct_type.is_some() {
                    bail!(
                        "{}: VariableType 只有 data_type = \"structure\" 才能配置 struct_type",
                        variable_type.id
                    );
                }
            }
        }
        validate_type_members(
            "VariableType",
            &variable_type.id,
            &variable_type.members,
            &config.enums,
            &config.struct_types,
        )?;
    }
    validate_variable_type_super_type_cycles(config)?;
    for variable_type in &config.variable_types {
        let has_incompatible_subtype = config.variable_types.iter().any(|child| {
            child.id != variable_type.id
                && child.data_type.is_some()
                && config.variable_type_reference_contains(
                    child.super_type.as_deref(),
                    &variable_type.id,
                )
                && !variable_type.accepts_subtype(child)
        });
        if has_incompatible_subtype {
            bail!(
                "{}: VariableType 的 data_type 与子类型不兼容",
                variable_type.id
            );
        }
    }

    validate_struct_types(config, &mut ids)?;
    validate_struct_type_super_type_cycles(config)?;
    validate_event_types(config, &mut ids)?;

    // 枚举类型定义：与对象/点位/方法/视图共用节点 ID 空间。
    for enum_config in &config.enums {
        reject_nul_text(
            &enum_config.id,
            "Enum browse_name",
            enum_config.browse_name(),
        )?;
        reject_nul_text(
            &enum_config.id,
            "Enum display_name",
            &enum_config.display_name,
        )?;
        if enum_config.id.trim().is_empty() {
            bail!("Enum ID 不能为空");
        }
        if enum_config.display_name.trim().is_empty() {
            bail!("{}: Enum display_name 不能为空", enum_config.id);
        }
        if enum_config.browse_name().trim().is_empty() {
            bail!("{}: Enum browse_name 不能为空白", enum_config.id);
        }
        if let Some(description) = enum_config.description.as_deref() {
            let trimmed = description.trim();
            if trimmed.is_empty() {
                bail!("{}: description 不能为空白", enum_config.id);
            }
            if trimmed.chars().count() > 200 {
                bail!("{}: description 超过 200 字符", enum_config.id);
            }
            reject_nul_text(&enum_config.id, "Enum description", description)?;
        }
        validate_node_namespace("Enum", &enum_config.id, enum_config.namespace.as_deref())?;
        if !ids.insert(enum_config.id.as_str()) {
            bail!("节点 ID 重复: {}", enum_config.id);
        }
        if enum_config.variants.is_empty() {
            bail!("{}: 枚举 variants 不能为空", enum_config.id);
        }
        let mut variant_names = HashSet::new();
        let mut variant_values = HashSet::new();
        for variant in &enum_config.variants {
            reject_nul_text(&enum_config.id, "枚举变体 name", &variant.name)?;
            if variant.name.trim().is_empty() {
                bail!("{}: 枚举变体 name 不能为空", enum_config.id);
            }
            if !variant_names.insert(variant.name.as_str()) {
                bail!("{}: 枚举变体名重复: {}", enum_config.id, variant.name);
            }
            if !variant_values.insert(variant.value) {
                bail!("{}: 枚举变体值重复: {}", enum_config.id, variant.value);
            }
            if let Some(display) = variant.display_name.as_deref() {
                reject_nul_text(&enum_config.id, "枚举变体 display_name", display)?;
                if display.trim().is_empty() {
                    bail!(
                        "{}: 枚举变体 {} display_name 不能为空白",
                        enum_config.id,
                        variant.name
                    );
                }
            }
        }
    }

    for object in &config.objects {
        reject_nul_text(&object.id, "Object browse_name", &object.browse_name)?;
        reject_nul_text(&object.id, "Object display_name", &object.display_name)?;
        if object.id.trim().is_empty() || object.browse_name.trim().is_empty() {
            bail!("Object ID 和 BrowseName 不能为空");
        }

        if let Some(description) = object.description.as_deref() {
            let trimmed = description.trim();
            if trimmed.is_empty() {
                bail!("{}: description 不能为空白", object.id);
            }
            if trimmed.chars().count() > 200 {
                bail!("{}: description 超过 200 字符", object.id);
            }
            reject_nul_text(&object.id, "Object description", description)?;
        }

        validate_node_namespace("Object", &object.id, object.namespace.as_deref())?;

        if let Some(type_definition) = object.type_definition.as_deref() {
            validate_type_reference("Object", &object.id, type_definition, &object_type_ids)?;
            if let Some(object_type) = config.object_type_by_reference(type_definition)
                && object_type.is_abstract
            {
                bail!(
                    "对象 {} 不能实例化抽象 ObjectType {}",
                    object.id,
                    object_type.id
                );
            }
        }

        if !ids.insert(object.id.as_str()) {
            bail!("节点 ID 重复: {}", object.id);
        }

        object_ids.insert(object.id.as_str());
    }

    // 父对象必须已定义，且不能形成环（对象只能挂在对象上，不能挂到点位）。
    for object in &config.objects {
        let Some(parent) = object.parent.as_deref() else {
            continue;
        };

        if parent == object.id {
            bail!("对象 {} 的 parent 不能指向自己", object.id);
        }

        if !object_ids.contains(parent) {
            bail!("对象 {} 引用了不存在的父对象 {}", object.id, parent);
        }

        // 父子 ns 一致性由端点视角的 validate_namespaces_for_endpoint 校验：
        // 同一份 points.toml 可能被多个端点按不同 URI 子集暴露，未暴露节点应跳过。

        let mut seen = HashSet::new();
        let mut current = Some(parent);

        while let Some(id) = current {
            if !seen.insert(id) {
                bail!("对象 {} 的 parent 存在循环依赖", object.id);
            }

            current = config
                .objects
                .iter()
                .find(|candidate| candidate.id == id)
                .and_then(|candidate| candidate.parent.as_deref());
        }
    }

    for point in &config.points {
        reject_nul_text(&point.id, "Point browse_name", &point.browse_name)?;
        reject_nul_text(&point.id, "Point display_name", &point.display_name)?;
        if point.id.trim().is_empty() || point.browse_name.trim().is_empty() {
            bail!("Point ID 和 BrowseName 不能为空");
        }

        // IoType 描述工业信号性质，必须与 DataType 的兼容矩阵一致；
        // 矩阵单点维护在 `PointIoType::accepts_data_type`。
        if let Some(io_type) = point.io_type
            && !io_type.accepts_data_type(point.data_type)
        {
            bail!(
                "{}: io_type = {} 与 data_type = {} 不兼容（{} 允许：{}）",
                point.id,
                io_type.label(),
                point.data_type.as_str(),
                io_type.label(),
                io_type_allowed_types(io_type),
            );
        }

        if let Some(dtsp) = &point.dtsp {
            reject_nul_text(&point.id, "Point dtsp.id", &dtsp.id)?;
            if dtsp.id.trim().is_empty() {
                bail!("{}: dtsp.id 不能为空", point.id);
            }
            if !dtsp_ids.insert(dtsp.id.as_str()) {
                bail!("{}: DTSP 点位 ID 重复: {}", point.id, dtsp.id);
            }
            if matches!(point.point_kind, PointKind::Telemetry | PointKind::Status)
                && point.access == PointAccess::ReadWrite
            {
                bail!(
                    "{}: dtsp 映射的 telemetry/status 点位必须为 read_only",
                    point.id
                );
            }
        }

        // 描述/工程单位会写进地址空间，限制长度避免配置失控。
        if let Some(description) = point.description.as_deref() {
            let trimmed = description.trim();
            if trimmed.is_empty() {
                bail!("{}: description 不能为空白", point.id);
            }
            if trimmed.chars().count() > 200 {
                bail!("{}: description 超过 200 字符", point.id);
            }
            reject_nul_text(&point.id, "Point description", description)?;
        }
        validate_stale_after_ms(&point.id, "stale_after_ms", point.stale_after_ms)?;
        validate_stale_after_ms(
            &point.id,
            "simulation.stale_after_ms",
            point
                .simulation
                .as_ref()
                .and_then(|source| source.stale_after_ms),
        )?;
        validate_stale_after_ms(
            &point.id,
            "modbus.stale_after_ms",
            point
                .modbus
                .as_ref()
                .and_then(|source| source.stale_after_ms),
        )?;
        validate_stale_after_ms(
            &point.id,
            "dtsp.stale_after_ms",
            point.dtsp.as_ref().and_then(|source| source.stale_after_ms),
        )?;
        if point.sample_interval_ms == Some(0) {
            bail!(
                "{}: sample_interval_ms 必须大于 0，或省略继承 [history].sample_interval_ms",
                point.id
            );
        }
        if let Some(deadband) = point.deadband
            && (!deadband.is_finite() || deadband < 0.0)
        {
            bail!("{}: deadband 必须是非负有限数", point.id);
        }
        if let Some(unit) = point.engineering_unit.as_deref() {
            reject_nul_text(&point.id, "Point engineering_unit", unit)?;
            let trimmed = unit.trim();
            if trimmed.is_empty() {
                bail!("{}: engineering_unit 不能为空白", point.id);
            }
            if trimmed.chars().count() > 32 {
                bail!("{}: engineering_unit 超过 32 字符", point.id);
            }
        }
        if let Some(unit_id) = point.engineering_unit_id {
            if point.engineering_unit.is_none() {
                bail!(
                    "{}: engineering_unit_id 必须与 engineering_unit 一起配置",
                    point.id
                );
            }
            if unit_id < 0 {
                bail!("{}: engineering_unit_id 不能为负数", point.id);
            }
        }

        validate_node_namespace("Point", &point.id, point.namespace.as_deref())?;

        if let Some(type_definition) = point.type_definition.as_deref() {
            validate_type_reference("Point", &point.id, type_definition, &variable_type_ids)?;
            if let Some(variable_type) = config.variable_type_by_reference(type_definition)
                && variable_type.is_abstract
            {
                bail!(
                    "点位 {} 不能实例化抽象 VariableType {}",
                    point.id,
                    variable_type.id
                );
            }
            if !config.point_type_definition_accepts(point) {
                bail!(
                    "点位 {} 的 data_type 与类型定义 {} 不兼容",
                    point.id,
                    type_definition
                );
            }
        }

        if !ids.insert(point.id.as_str()) {
            bail!("节点 ID 重复: {}", point.id);
        }

        if !object_ids.contains(point.parent.as_str()) {
            bail!("点位 {} 引用了不存在的父对象 {}", point.id, point.parent);
        }

        // 点位与父对象的 ns 一致性同样按端点校验；未暴露的点位由服务端跳过。

        if let Some(modbus) = &point.modbus {
            validate_modbus_address(point, modbus)?;
        }

        if point.data_type == PointDataType::Structure {
            let Some(struct_name) = point.struct_type.as_deref() else {
                bail!(
                    "{}: data_type = \"structure\" 必须配置 struct_type",
                    point.id
                );
            };
            let Some(struct_type) = config
                .struct_types
                .iter()
                .find(|item| item.id == struct_name)
            else {
                bail!("{}: 引用了不存在的结构类型 {struct_name}", point.id);
            };
            if point.enum_type.is_some() {
                bail!("{}: structure 点位不能配置 enum_type", point.id);
            }
            validate_structure_initial_value(
                point,
                struct_type,
                &config.enums,
                &config.struct_types,
            )
            .map_err(|message| anyhow::anyhow!("{}: {message}", point.id))?;
        } else {
            if point.struct_type.is_some() {
                bail!(
                    "{}: 只有 data_type = \"structure\" 才可配置 struct_type",
                    point.id
                );
            }
            if point.data_type == PointDataType::Enum {
                let Some(enum_name) = point.enum_type.as_deref() else {
                    bail!("{}: data_type = \"enum\" 必须配置 enum_type", point.id);
                };
                let Some(enum_config) = config.enums.iter().find(|item| item.id == enum_name)
                else {
                    bail!("{}: 引用了不存在的枚举类型 {enum_name}", point.id);
                };
                let value = point
                    .initial_value
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("{}: 缺少 initial_value", point.id))?;
                enum_config
                    .resolve_value(value)
                    .map_err(|message| anyhow::anyhow!("{}: {message}", point.id))?;
            } else {
                if point.enum_type.is_some() {
                    bail!("{}: 只有 data_type = \"enum\" 才可配置 enum_type", point.id);
                }
                if let Err(message) = validate_initial_value(point) {
                    bail!("{}: {}", point.id, message);
                }
            }
        }

        if let Some(sim) = &point.simulation {
            if point.data_type != PointDataType::Double {
                bail!("{}: Simulation 当前只支持 Double 类型", point.id);
            }
            if sim.enabled {
                if sim.interval_ms == 0 {
                    bail!("{}: 更新周期必须大于 0", point.id);
                }

                if !sim.min.is_finite()
                    || !sim.max.is_finite()
                    || !sim.step.is_finite()
                    || sim.step <= 0.0
                    || sim.min >= sim.max
                {
                    bail!("{}: 模拟参数无效", point.id);
                }

                if let Some(initial) = point.initial_value.as_ref().and_then(|value| {
                    value
                        .as_float()
                        .or_else(|| value.as_integer().map(|n| n as f64))
                }) && (initial < sim.min || initial > sim.max)
                {
                    bail!("{}: 初始值超出模拟范围", point.id);
                }
            }
        }

        if point.limits.is_some()
            && (point.engineering_range.is_some() || point.write_limits.is_some())
        {
            bail!(
                "{}: 已弃用的 limits 不能与 engineering_range / write_limits 同时配置；请只保留新字段",
                point.id
            );
        }
        if let Some(range) = &point.engineering_range {
            validate_engineering_range(&point.id, "engineering_range", *range, point.data_type)?;
        }
        if let Some(limits) = &point.write_limits {
            validate_write_limits(&point.id, "write_limits", *limits, point.data_type)?;
        }
        if let Some(limits) = &point.limits {
            validate_write_limits(
                &point.id,
                "limits",
                limits.as_write_limits(),
                point.data_type,
            )?;
        }
    }

    crate::methods::validate_methods(config)?;
    validate_views(config)?;
    validate_events(config)?;

    Ok(())
}

/// 自定义 View 校验：View ID 与对象/点位/方法共用命名空间，引用目标必须存在。
fn validate_views(config: &PointsConfig) -> Result<()> {
    let object_ids: HashSet<&str> = config
        .objects
        .iter()
        .map(|object| object.id.as_str())
        .collect();
    let point_ids: HashSet<&str> = config
        .points
        .iter()
        .map(|point| point.id.as_str())
        .collect();
    let method_ids: HashSet<&str> = config
        .methods
        .iter()
        .map(|method| method.id.as_str())
        .collect();

    let enum_ids: HashSet<&str> = config
        .enums
        .iter()
        .map(|enum_config| enum_config.id.as_str())
        .collect();
    let type_ids: HashSet<&str> = config
        .object_types
        .iter()
        .map(|item| item.id.as_str())
        .chain(config.variable_types.iter().map(|item| item.id.as_str()))
        .chain(config.struct_types.iter().map(|item| item.id.as_str()))
        .chain(config.event_types.iter().map(|item| item.id.as_str()))
        .collect();
    let mut used_ids: HashSet<&str> = object_ids
        .iter()
        .chain(point_ids.iter())
        .chain(method_ids.iter())
        .chain(enum_ids.iter())
        .chain(type_ids.iter())
        .copied()
        .collect();
    let mut view_ids = HashSet::new();

    for view in &config.views {
        reject_nul_text(&view.id, "View browse_name", view.browse_name())?;
        reject_nul_text(&view.id, "View display_name", &view.display_name)?;
        if view.id.trim().is_empty() || view.browse_name().trim().is_empty() {
            bail!("View ID 和 BrowseName 不能为空");
        }
        if view.display_name.trim().is_empty() {
            bail!("{}: View display_name 不能为空", view.id);
        }
        if view.display_name.chars().count() > 100 {
            bail!("{}: View display_name 超过 100 字符", view.id);
        }
        if let Some(description) = view.description.as_deref() {
            let trimmed = description.trim();
            if trimmed.is_empty() {
                bail!("{}: View description 不能为空白", view.id);
            }
            if trimmed.chars().count() > 200 {
                bail!("{}: View description 超过 200 字符", view.id);
            }
            reject_nul_text(&view.id, "View description", description)?;
        }

        validate_node_namespace("View", &view.id, view.namespace.as_deref())?;

        if !view_ids.insert(view.id.as_str()) {
            bail!("View ID 重复: {}", view.id);
        }
        if !used_ids.insert(view.id.as_str()) {
            bail!("节点 ID 重复: {}", view.id);
        }

        if view.nodes.is_empty() {
            bail!("{}: View nodes 不能为空", view.id);
        }

        let mut seen = HashSet::new();
        for target in &view.nodes {
            if !object_ids.contains(target.as_str()) && !point_ids.contains(target.as_str()) {
                bail!(
                    "{}: View 引用了不存在的节点 {}（只支持 objects/points）",
                    view.id,
                    target
                );
            }
            // View 与目标的跨 ns 一致性由端点校验负责；未暴露目标应跳过。
            if !seen.insert(target.as_str()) {
                bail!("{}: View 节点重复引用 {}", view.id, target);
            }
        }
    }

    Ok(())
}

/// 事件规则校验：事件源对象、数值点位与阈值必须在启动前闭合。
fn validate_event_types<'a>(config: &'a PointsConfig, ids: &mut HashSet<&'a str>) -> Result<()> {
    let event_type_ids: HashSet<&str> = config
        .event_types
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    for event_type in &config.event_types {
        validate_type_definition_common(
            "EventType",
            &event_type.id,
            event_type.namespace.as_deref(),
            event_type.browse_name(),
            &event_type.display_name,
            event_type.description.as_deref(),
        )?;
        if !ids.insert(event_type.id.as_str()) {
            bail!("节点 ID 重复: {}", event_type.id);
        }
        if let Some(super_type) = event_type.super_type.as_deref() {
            validate_super_type("EventType", &event_type.id, super_type, &event_type_ids)?;
            if config
                .event_type_by_reference(super_type)
                .is_some_and(|parent| parent.id == event_type.id)
            {
                bail!("{}: EventType 的 super_type 不能指向自身", event_type.id);
            }
        }
        let mut names = HashSet::new();
        for field in &event_type.fields {
            reject_nul_text(&event_type.id, "EventType 字段名", &field.name)?;
            if field.name.trim().is_empty() {
                bail!("{}: EventType 字段名不能为空", event_type.id);
            }
            if !names.insert(field.name.as_str()) {
                bail!("{}: EventType 字段名重复: {}", event_type.id, field.name);
            }
            if let Some(description) = field.description.as_deref() {
                let trimmed = description.trim();
                if trimmed.is_empty() {
                    bail!(
                        "{}: EventType 字段 {} description 不能为空白",
                        event_type.id,
                        field.name
                    );
                }
                if trimmed.chars().count() > 200 {
                    bail!(
                        "{}: EventType 字段 {} description 超过 200 字符",
                        event_type.id,
                        field.name
                    );
                }
                reject_nul_text(&event_type.id, "EventType 字段 description", description)?;
            }
        }
    }
    validate_event_type_super_type_cycles(config)?;
    for event_type in &config.event_types {
        let effective = crate::events::event_type_fields(&config.event_types, &event_type.id);
        if effective.is_empty() {
            bail!("{}: EventType 的 fields 不能为空", event_type.id);
        }
        if effective.len() > 32 {
            bail!("{}: EventType 的 fields 不能超过 32 个", event_type.id);
        }
        let mut names = HashSet::new();
        for field in effective {
            if !names.insert(field.name.as_str()) {
                bail!(
                    "{}: EventType 字段名重复（含继承字段）: {}",
                    event_type.id,
                    field.name
                );
            }
        }
    }
    Ok(())
}

fn validate_events(config: &PointsConfig) -> Result<()> {
    let object_ids: HashSet<&str> = config
        .objects
        .iter()
        .map(|object| object.id.as_str())
        .collect();
    let points: std::collections::HashMap<&str, &PointConfig> = config
        .points
        .iter()
        .map(|point| (point.id.as_str(), point))
        .collect();
    let mut event_ids = HashSet::new();

    for event in &config.events {
        if event.id.trim().is_empty() {
            bail!("事件 ID 不能为空");
        }
        if !event_ids.insert(event.id.as_str()) {
            bail!("事件 ID 重复: {}", event.id);
        }
        if event.display_name.trim().is_empty() {
            bail!("{}: display_name 不能为空", event.id);
        }
        if event.display_name.chars().count() > 100 {
            bail!("{}: display_name 超过 100 字符", event.id);
        }
        if !event.threshold.is_finite() {
            bail!("{}: threshold 必须是有限数", event.id);
        }
        if !(1..=1000).contains(&event.severity) {
            bail!("{}: severity 需在 1..=1000 之间", event.id);
        }
        if let Some(message) = event.message.as_deref() {
            if message.trim().is_empty() {
                bail!("{}: message 不能为空白", event.id);
            }
            if message.chars().count() > 200 {
                bail!("{}: message 超过 200 字符", event.id);
            }
        }
        if !object_ids.contains(event.source.as_str()) {
            bail!("{}: 事件源对象不存在: {}", event.id, event.source);
        }

        let point = points
            .get(event.point.as_str())
            .with_context(|| format!("{}: 事件点位不存在: {}", event.id, event.point))?;
        if !matches!(
            point.data_type,
            PointDataType::Int32 | PointDataType::Int64 | PointDataType::Double
        ) {
            bail!(
                "{}: 事件点位 {} 必须是标量数值类型（Int32/Int64/Double）",
                event.id,
                event.point
            );
        }

        match event.event_type.as_deref() {
            None => {
                if !event.fields.is_empty() {
                    bail!("{}: 未配置 event_type 时不能配置 fields", event.id);
                }
            }
            Some(type_id) => {
                if !config.event_types.iter().any(|item| item.id == type_id) {
                    bail!("{}: 引用了不存在的 event_type: {}", event.id, type_id);
                }
                for (name, raw) in &event.fields {
                    let Some(field) =
                        crate::events::event_type_field(&config.event_types, type_id, name)
                    else {
                        bail!(
                            "{}: 字段 {} 未在 event_type {} 中声明",
                            event.id,
                            name,
                            type_id
                        );
                    };
                    crate::events::resolve_event_field(event, field, raw, event.threshold)
                        .with_context(|| format!("{}: 字段 {} 取值无效", event.id, name))?;
                }
            }
        }
    }

    Ok(())
}

fn validate_initial_value(point: &PointConfig) -> Result<(), String> {
    if point.data_type == PointDataType::Struct {
        return Err("结构体点位请通过 load_points 加载（需要展开为对象与子点位）".into());
    }

    let value = point.initial_value.as_ref().ok_or("缺少 initial_value")?;

    match point.data_type {
        PointDataType::Boolean => {
            if value.as_bool().is_none() {
                return Err("Boolean 初始值必须为 true/false".into());
            }
        }

        PointDataType::Int32 => {
            let n = value.as_integer().ok_or("Int32 初始值必须为整数")?;

            i32::try_from(n).map_err(|_| "Int32 初始值超出范围")?;
        }

        PointDataType::Int64 => {
            if value.as_integer().is_none() {
                return Err("Int64 初始值必须为整数".into());
            }
        }

        PointDataType::Double => {
            let n = value
                .as_float()
                .or_else(|| value.as_integer().map(|n| n as f64))
                .ok_or("Double 初始值必须为数字")?;

            if !n.is_finite() {
                return Err("Double 初始值必须是有限数".into());
            }
        }

        PointDataType::String => {
            let Some(text) = value.as_str() else {
                return Err("String 初始值必须为字符串".into());
            };
            if text.contains('\0') {
                return Err("String 初始值不能包含 NUL 字符".into());
            }
        }

        PointDataType::DoubleArray => {
            let items = value.as_array().ok_or("DoubleArray 初始值必须是数组")?;
            if items.is_empty() {
                return Err("DoubleArray 初始值不能为空数组".into());
            }
            for item in items {
                let n = item
                    .as_float()
                    .or_else(|| item.as_integer().map(|n| n as f64))
                    .ok_or("DoubleArray 元素必须是数字")?;
                if !n.is_finite() {
                    return Err("DoubleArray 元素不能是 NaN/Infinity".into());
                }
            }
        }

        PointDataType::Int32Array => {
            let items = value.as_array().ok_or("Int32Array 初始值必须是数组")?;
            if items.is_empty() {
                return Err("Int32Array 初始值不能为空数组".into());
            }
            for item in items {
                let n = item.as_integer().ok_or("Int32Array 元素必须是整数")?;
                i32::try_from(n).map_err(|_| "Int32Array 元素超出 Int32 范围")?;
            }
        }

        PointDataType::Struct => unreachable!("结构体在上方已拦截"),
        PointDataType::Enum => unreachable!("枚举在 validate_points 中按枚举定义单独校验"),
        PointDataType::Structure => unreachable!("结构体在 validate_points 中按结构类型单独校验"),
    }

    Ok(())
}

/// 校验点位上的 Modbus 地址映射。
///
/// 规则刻意严格：地址/编码一旦写错，采集端读回来的是「看起来正常的错值」，
/// 比读不到更难发现，所以在启动阶段就把不可能的组合拦下来。
fn validate_modbus_address(point: &PointConfig, modbus: &ModbusAddressConfig) -> Result<()> {
    use crate::points::{ModbusRawType, PointDataType};

    // 目标类型决定了能承载什么：字符串/数组/结构体在 Modbus 单值寄存器里没有对应编码。
    match point.data_type {
        PointDataType::Boolean
        | PointDataType::Int32
        | PointDataType::Enum
        | PointDataType::Double => {}
        PointDataType::Int64 => bail!(
            "{}: Int64 在 Modbus 里需要 4 个寄存器，当前实现不支持（请用 double + scale 拆分）",
            point.id
        ),
        other => bail!(
            "{}: Modbus 采集不支持 data_type = {other:?}（仅 boolean / int32 / enum / double）",
            point.id
        ),
    }

    let raw = modbus.raw.unwrap_or(match point.data_type {
        PointDataType::Boolean => ModbusRawType::Bool,
        PointDataType::Int32 | PointDataType::Enum => ModbusRawType::I32,
        // double 默认按 32 位浮点读；整数寄存器 + scale 要显式写 raw。
        _ => ModbusRawType::F32,
    });

    if raw == ModbusRawType::Bool {
        if !modbus.register.is_bit() {
            bail!(
                "{}: raw = bool 只能用 coil / discrete 区（现为 {:?}）",
                point.id,
                modbus.register
            );
        }
    } else if modbus.register.is_bit() {
        bail!(
            "{}: coil / discrete 区只能配 raw = bool（现为 {}）",
            point.id,
            raw.as_str()
        );
    }

    if point.data_type == PointDataType::Boolean && raw != ModbusRawType::Bool {
        bail!("{}: boolean 点位在 Modbus 侧必须用 raw = bool", point.id);
    }

    // 位区只有 1 bit，不承载寄存器编码；只有 boolean 目标类型有意义。
    // 否则 decode_binding 会在每次轮询时报类型不匹配，点位永远停在 Bad。
    if point.data_type == PointDataType::Double && modbus.register.is_bit() {
        bail!(
            "{}: double 点位不能用 coil / discrete 区（位区只支持 boolean）",
            point.id
        );
    }

    if matches!(point.data_type, PointDataType::Int32 | PointDataType::Enum)
        && matches!(raw, ModbusRawType::F32 | ModbusRawType::Bool)
    {
        bail!(
            "{}: int32 / enum 点位不能用 raw = {}",
            point.id,
            raw.as_str()
        );
    }

    if let Some(scale) = modbus.scale
        && (!scale.is_finite() || scale == 0.0)
    {
        bail!(
            "{}: modbus.scale 必须是有限的非 0 值（现为 {scale}）",
            point.id
        );
    }

    if let Some(offset) = modbus.offset
        && !offset.is_finite()
    {
        bail!("{}: modbus.offset 必须是有限值（现为 {offset}）", point.id);
    }

    let count = if modbus.register.is_bit() {
        1
    } else {
        raw.register_count()
    };
    let end = u32::from(modbus.address) + u32::from(count);
    if end > 65_536 {
        bail!(
            "{}: 地址 {} + {} 个寄存器超出 65535",
            point.id,
            modbus.address,
            count
        );
    }

    Ok(())
}

/// 校验 VariableType 自身 `data_type` 引用枚举/结构类型时的端点 namespace 一致性与可见性。
fn validate_variable_type_data_type_endpoint(
    endpoint_id: &str,
    variable_type: &crate::VariableTypeConfig,
    own_ns: &str,
    enum_ns: &std::collections::HashMap<&str, &str>,
    struct_type_ns: &std::collections::HashMap<&str, &str>,
    exposed: &HashSet<&str>,
) -> Result<()> {
    match variable_type.data_type {
        Some(PointDataType::Enum) => {
            let Some(enum_type) = variable_type.enum_type.as_deref() else {
                bail!(
                    "端点 {endpoint_id}: VariableType {} 设置 data_type = \"enum\" 但缺少 enum_type",
                    variable_type.id
                );
            };
            let Some(&enum_uri) = enum_ns.get(enum_type) else {
                bail!(
                    "端点 {endpoint_id}: VariableType {} 引用了不存在的枚举类型 {enum_type}",
                    variable_type.id
                );
            };
            if !exposed.contains(enum_uri) {
                bail!(
                    "端点 {endpoint_id}: VariableType {} 的枚举类型 {enum_type} 的 namespace {enum_uri} 未在该端点 namespace_uris 中暴露",
                    variable_type.id
                );
            }
            if own_ns != enum_uri {
                bail!(
                    "端点 {endpoint_id}: VariableType {} 的 namespace {own_ns} 与枚举类型 {enum_type} 的 namespace {enum_uri} 不一致",
                    variable_type.id
                );
            }
        }
        Some(PointDataType::Structure) => {
            let Some(struct_type) = variable_type.struct_type.as_deref() else {
                bail!(
                    "端点 {endpoint_id}: VariableType {} 设置 data_type = \"structure\" 但缺少 struct_type",
                    variable_type.id
                );
            };
            let Some(&struct_uri) = struct_type_ns.get(struct_type) else {
                bail!(
                    "端点 {endpoint_id}: VariableType {} 引用了不存在的结构类型 {struct_type}",
                    variable_type.id
                );
            };
            if !exposed.contains(struct_uri) {
                bail!(
                    "端点 {endpoint_id}: VariableType {} 的结构类型 {struct_type} 的 namespace {struct_uri} 未在该端点 namespace_uris 中暴露",
                    variable_type.id
                );
            }
            if own_ns != struct_uri {
                bail!(
                    "端点 {endpoint_id}: VariableType {} 的 namespace {own_ns} 与结构类型 {struct_type} 的 namespace {struct_uri} 不一致",
                    variable_type.id
                );
            }
        }
        _ => {}
    }
    Ok(())
}

/// 校验类型成员引用枚举/结构类型时的端点 namespace 一致性与可见性。
#[allow(clippy::too_many_arguments)]
fn validate_member_type_endpoint(
    endpoint_id: &str,
    kind: &str,
    type_id: &str,
    own_ns: &str,
    members: &[crate::TypeMemberConfig],
    enum_ns: &std::collections::HashMap<&str, &str>,
    struct_type_ns: &std::collections::HashMap<&str, &str>,
    exposed: &HashSet<&str>,
) -> Result<()> {
    for member in members {
        if let Some(enum_type) = member.enum_type.as_deref() {
            let Some(&enum_uri) = enum_ns.get(enum_type) else {
                bail!(
                    "端点 {endpoint_id}: {kind} {type_id} 成员 {} 引用了不存在的枚举类型 {enum_type}",
                    member.browse_name
                );
            };
            if !exposed.contains(enum_uri) {
                bail!(
                    "端点 {endpoint_id}: {kind} {type_id} 成员 {} 的枚举类型 {enum_type} 的 namespace {enum_uri} 未在该端点 namespace_uris 中暴露",
                    member.browse_name
                );
            }
            if own_ns != enum_uri {
                bail!(
                    "端点 {endpoint_id}: {kind} {type_id} 成员 {} 的 namespace {own_ns} 与枚举类型 {enum_type} 的 namespace {enum_uri} 不一致",
                    member.browse_name
                );
            }
        }
        if let Some(struct_type) = member.struct_type.as_deref() {
            let Some(&struct_uri) = struct_type_ns.get(struct_type) else {
                bail!(
                    "端点 {endpoint_id}: {kind} {type_id} 成员 {} 引用了不存在的结构类型 {struct_type}",
                    member.browse_name
                );
            };
            if !exposed.contains(struct_uri) {
                bail!(
                    "端点 {endpoint_id}: {kind} {type_id} 成员 {} 的结构类型 {struct_type} 的 namespace {struct_uri} 未在该端点 namespace_uris 中暴露",
                    member.browse_name
                );
            }
            if own_ns != struct_uri {
                bail!(
                    "端点 {endpoint_id}: {kind} {type_id} 成员 {} 的 namespace {own_ns} 与结构类型 {struct_type} 的 namespace {struct_uri} 不一致",
                    member.browse_name
                );
            }
        }
    }
    Ok(())
}

/// 端点视角的命名空间校验：检查父子/方法/View 的 ns 一致性，并返回「节点 ns
/// 未在该端点暴露、将被跳过」的 warning。
///
/// 同一个 `points.toml` 可以被多个端点按不同 URI 子集暴露，因此「未暴露」只是
/// warning，不阻断启动；但一旦父节点与子节点都暴露，二者 ns 必须一致。
pub fn validate_namespaces_for_endpoint(
    points: &PointsConfig,
    namespace_uris: &[String],
    endpoint_id: &str,
) -> Result<Vec<String>> {
    let Some(primary) = namespace_uris.first().map(String::as_str) else {
        bail!("端点 {endpoint_id} 未配置 namespace_uris");
    };
    let exposed: HashSet<&str> = namespace_uris.iter().map(String::as_str).collect();
    let mut warnings = Vec::new();

    let object_ns: std::collections::HashMap<&str, &str> = points
        .objects
        .iter()
        .map(|object| {
            (
                object.id.as_str(),
                object.namespace.as_deref().unwrap_or(primary),
            )
        })
        .collect();
    let point_ns: std::collections::HashMap<&str, &str> = points
        .points
        .iter()
        .map(|point| {
            (
                point.id.as_str(),
                point.namespace.as_deref().unwrap_or(primary),
            )
        })
        .collect();

    let enum_ns: std::collections::HashMap<&str, &str> = points
        .enums
        .iter()
        .map(|enum_config| {
            (
                enum_config.id.as_str(),
                enum_config.namespace.as_deref().unwrap_or(primary),
            )
        })
        .collect();
    let object_type_ns: std::collections::HashMap<&str, &str> = points
        .object_types
        .iter()
        .map(|item| {
            (
                item.id.as_str(),
                item.namespace.as_deref().unwrap_or(primary),
            )
        })
        .collect();
    let variable_type_ns: std::collections::HashMap<&str, &str> = points
        .variable_types
        .iter()
        .map(|item| {
            (
                item.id.as_str(),
                item.namespace.as_deref().unwrap_or(primary),
            )
        })
        .collect();
    let struct_type_ns: std::collections::HashMap<&str, &str> = points
        .struct_types
        .iter()
        .map(|item| {
            (
                item.id.as_str(),
                item.namespace.as_deref().unwrap_or(primary),
            )
        })
        .collect();
    let event_type_ns: std::collections::HashMap<&str, &str> = points
        .event_types
        .iter()
        .map(|item| {
            (
                item.id.as_str(),
                item.namespace.as_deref().unwrap_or(primary),
            )
        })
        .collect();

    let mut warn_skipped = |kind: &str, id: &str, uri: &str, reason: &str| {
        warnings.push(format!(
            "端点 {endpoint_id} 跳过 {kind} {id}：namespace {uri} {reason}"
        ));
    };

    for enum_config in &points.enums {
        let own = enum_ns[enum_config.id.as_str()];
        if !exposed.contains(own) {
            warn_skipped(
                "Enum",
                &enum_config.id,
                own,
                "未在该端点 namespace_uris 中暴露",
            );
        }
    }
    for item in &points.object_types {
        let own = object_type_ns[item.id.as_str()];
        if !exposed.contains(own) {
            warn_skipped(
                "ObjectType",
                &item.id,
                own,
                "未在该端点 namespace_uris 中暴露",
            );
            continue;
        }
        if let Some(super_type) = item.super_type.as_deref()
            && let Some(parent) = points.object_type_by_reference(super_type)
            && let Some(&super_ns) = object_type_ns.get(parent.id.as_str())
        {
            if !exposed.contains(super_ns) {
                warn_skipped(
                    "ObjectType",
                    &item.id,
                    own,
                    &format!("的父类型 {} 的 namespace {super_ns} 未暴露", parent.id),
                );
                continue;
            }
            if own != super_ns {
                bail!(
                    "端点 {endpoint_id}: ObjectType {} 的 namespace {own} 与父类型 {} 的 namespace {super_ns} 不一致",
                    item.id,
                    parent.id
                );
            }
        }
        validate_member_type_endpoint(
            endpoint_id,
            "ObjectType",
            &item.id,
            own,
            &item.members,
            &enum_ns,
            &struct_type_ns,
            &exposed,
        )?;
    }
    for item in &points.variable_types {
        let own = variable_type_ns[item.id.as_str()];
        if !exposed.contains(own) {
            warn_skipped(
                "VariableType",
                &item.id,
                own,
                "未在该端点 namespace_uris 中暴露",
            );
            continue;
        }
        if let Some(super_type) = item.super_type.as_deref()
            && let Some(parent) = points.variable_type_by_reference(super_type)
            && let Some(&super_ns) = variable_type_ns.get(parent.id.as_str())
        {
            if !exposed.contains(super_ns) {
                warn_skipped(
                    "VariableType",
                    &item.id,
                    own,
                    &format!("的父类型 {} 的 namespace {super_ns} 未暴露", parent.id),
                );
                continue;
            }
            if own != super_ns {
                bail!(
                    "端点 {endpoint_id}: VariableType {} 的 namespace {own} 与父类型 {} 的 namespace {super_ns} 不一致",
                    item.id,
                    parent.id
                );
            }
        }
        validate_member_type_endpoint(
            endpoint_id,
            "VariableType",
            &item.id,
            own,
            &item.members,
            &enum_ns,
            &struct_type_ns,
            &exposed,
        )?;
        validate_variable_type_data_type_endpoint(
            endpoint_id,
            item,
            own,
            &enum_ns,
            &struct_type_ns,
            &exposed,
        )?;
    }

    for item in &points.struct_types {
        let own = struct_type_ns[item.id.as_str()];
        if !exposed.contains(own) {
            warn_skipped(
                "StructType",
                &item.id,
                own,
                "未在该端点 namespace_uris 中暴露",
            );
            continue;
        }
        if let Some(super_type) = item.super_type.as_deref()
            && let Some(parent) = points.struct_type_by_reference(super_type)
            && let Some(&super_ns) = struct_type_ns.get(parent.id.as_str())
        {
            if !exposed.contains(super_ns) {
                warn_skipped(
                    "StructType",
                    &item.id,
                    own,
                    &format!("的父类型 {} 的 namespace {super_ns} 未暴露", parent.id),
                );
                continue;
            }
            if own != super_ns {
                bail!(
                    "端点 {endpoint_id}: StructType {} 的 namespace {own} 与父类型 {} 的 namespace {super_ns} 不一致",
                    item.id,
                    parent.id
                );
            }
        }
        for field in &item.fields {
            if let Some(enum_type) = field.enum_type.as_deref() {
                let Some(&enum_uri) = enum_ns.get(enum_type) else {
                    bail!(
                        "端点 {endpoint_id}: StructType {} 字段 {} 引用了不存在的枚举类型 {enum_type}",
                        item.id,
                        field.name
                    );
                };
                if !exposed.contains(enum_uri) {
                    bail!(
                        "端点 {endpoint_id}: StructType {} 字段 {} 的枚举类型 {enum_type} 的 namespace {enum_uri} 未在该端点 namespace_uris 中暴露",
                        item.id,
                        field.name
                    );
                }
                if own != enum_uri {
                    bail!(
                        "端点 {endpoint_id}: StructType {} 字段 {} 的 namespace {own} 与枚举类型 {enum_type} 的 namespace {enum_uri} 不一致",
                        item.id,
                        field.name
                    );
                }
            }
            if let Some(struct_name) = field.struct_type.as_deref() {
                let Some(&nested_uri) = struct_type_ns.get(struct_name) else {
                    bail!(
                        "端点 {endpoint_id}: StructType {} 字段 {} 引用了不存在的结构类型 {struct_name}",
                        item.id,
                        field.name
                    );
                };
                if !exposed.contains(nested_uri) {
                    bail!(
                        "端点 {endpoint_id}: StructType {} 字段 {} 的结构类型 {struct_name} 的 namespace {nested_uri} 未在该端点 namespace_uris 中暴露",
                        item.id,
                        field.name
                    );
                }
                if own != nested_uri {
                    bail!(
                        "端点 {endpoint_id}: StructType {} 字段 {} 的 namespace {own} 与结构类型 {struct_name} 的 namespace {nested_uri} 不一致",
                        item.id,
                        field.name
                    );
                }
            }
        }
    }
    for item in &points.event_types {
        let own = event_type_ns[item.id.as_str()];
        if !exposed.contains(own) {
            warn_skipped(
                "EventType",
                &item.id,
                own,
                "未在该端点 namespace_uris 中暴露",
            );
            continue;
        }
        if let Some(super_type) = item.super_type.as_deref()
            && let Some(parent) = points.event_type_by_reference(super_type)
            && let Some(&super_ns) = event_type_ns.get(parent.id.as_str())
        {
            if !exposed.contains(super_ns) {
                warn_skipped(
                    "EventType",
                    &item.id,
                    own,
                    &format!("的父类型 {} 的 namespace {super_ns} 未暴露", parent.id),
                );
                continue;
            }
            if own != super_ns {
                bail!(
                    "端点 {endpoint_id}: EventType {} 的 namespace {own} 与父类型 {} 的 namespace {super_ns} 不一致",
                    item.id,
                    parent.id
                );
            }
        }
    }
    for object in &points.objects {
        let own = object_ns[object.id.as_str()];
        if !exposed.contains(own) {
            warn_skipped(
                "Object",
                &object.id,
                own,
                "未在该端点 namespace_uris 中暴露",
            );
            continue;
        }
        if let Some(type_definition) = object.type_definition.as_deref()
            && let Some(object_type) = points.object_type_by_reference(type_definition)
            && let Some(&type_ns) = object_type_ns.get(object_type.id.as_str())
        {
            if !exposed.contains(type_ns) {
                warn_skipped(
                    "Object",
                    &object.id,
                    own,
                    &format!("的类型 {} 的 namespace {type_ns} 未暴露", object_type.id),
                );
                continue;
            }
            if own != type_ns {
                bail!(
                    "端点 {endpoint_id}: Object {} 的 namespace {own} 与类型 {} 的 namespace {type_ns} 不一致",
                    object.id,
                    object_type.id
                );
            }
        }
        let Some(parent) = object.parent.as_deref() else {
            continue;
        };
        let Some(&parent_ns) = object_ns.get(parent) else {
            bail!(
                "端点 {endpoint_id}: Object {} 引用了不存在的父对象 {parent}",
                object.id
            );
        };
        if !exposed.contains(parent_ns) {
            warn_skipped(
                "Object",
                &object.id,
                own,
                &format!("的父对象 {parent} 的 namespace {parent_ns} 未暴露"),
            );
            continue;
        }
        if own != parent_ns {
            bail!(
                "端点 {endpoint_id}: Object {} 的 namespace {own} 与父对象 {parent} 的 namespace {parent_ns} 不一致",
                object.id
            );
        }
    }

    for point in &points.points {
        let own = point_ns[point.id.as_str()];
        if !exposed.contains(own) {
            warn_skipped("Point", &point.id, own, "未在该端点 namespace_uris 中暴露");
            continue;
        }
        let Some(&parent_ns) = object_ns.get(point.parent.as_str()) else {
            bail!(
                "端点 {endpoint_id}: Point {} 引用了不存在的父对象 {}",
                point.id,
                point.parent
            );
        };
        if !exposed.contains(parent_ns) {
            warn_skipped(
                "Point",
                &point.id,
                own,
                &format!("的父对象 {} 的 namespace {parent_ns} 未暴露", point.parent),
            );
            continue;
        }
        if own != parent_ns {
            bail!(
                "端点 {endpoint_id}: Point {} 的 namespace {own} 与父对象 {} 的 namespace {parent_ns} 不一致",
                point.id,
                point.parent
            );
        }
        if let Some(enum_type) = point.enum_type.as_deref() {
            let Some(&enum_uri) = enum_ns.get(enum_type) else {
                bail!(
                    "端点 {endpoint_id}: Point {} 引用了不存在的枚举类型 {enum_type}",
                    point.id
                );
            };
            if !exposed.contains(enum_uri) {
                warn_skipped(
                    "Point",
                    &point.id,
                    own,
                    &format!("的枚举类型 {enum_type} 的 namespace {enum_uri} 未暴露"),
                );
                continue;
            }
            if own != enum_uri {
                bail!(
                    "端点 {endpoint_id}: Point {} 的 namespace {own} 与枚举类型 {enum_type} 的 namespace {enum_uri} 不一致",
                    point.id
                );
            }
        }
        if let Some(struct_type) = point.struct_type.as_deref() {
            let Some(&struct_ns) = struct_type_ns.get(struct_type) else {
                bail!(
                    "端点 {endpoint_id}: Point {} 引用了不存在的结构类型 {struct_type}",
                    point.id
                );
            };
            if !exposed.contains(struct_ns) {
                warn_skipped(
                    "Point",
                    &point.id,
                    own,
                    &format!("的结构类型 {struct_type} 的 namespace {struct_ns} 未暴露"),
                );
                continue;
            }
            if own != struct_ns {
                bail!(
                    "端点 {endpoint_id}: Point {} 的 namespace {own} 与结构类型 {struct_type} 的 namespace {struct_ns} 不一致",
                    point.id
                );
            }
        }
        if let Some(type_definition) = point.type_definition.as_deref()
            && let Some(variable_type) = points.variable_type_by_reference(type_definition)
            && let Some(&type_ns) = variable_type_ns.get(variable_type.id.as_str())
        {
            if !exposed.contains(type_ns) {
                warn_skipped(
                    "Point",
                    &point.id,
                    own,
                    &format!(
                        "的变量类型 {} 的 namespace {type_ns} 未暴露",
                        variable_type.id
                    ),
                );
                continue;
            }
            if own != type_ns {
                bail!(
                    "端点 {endpoint_id}: Point {} 的 namespace {own} 与变量类型 {} 的 namespace {type_ns} 不一致",
                    point.id,
                    variable_type.id
                );
            }
        }
    }

    for method in &points.methods {
        let Some(&parent_ns) = object_ns.get(method.parent.as_str()) else {
            bail!(
                "端点 {endpoint_id}: Method {} 引用了不存在的父对象 {}",
                method.id,
                method.parent
            );
        };
        let Some(&target_ns) = point_ns.get(method.target.as_str()) else {
            bail!(
                "端点 {endpoint_id}: Method {} 引用了不存在的目标点位 {}",
                method.id,
                method.target
            );
        };
        // 方法节点随父对象命名空间注册；不单独声明 ns。
        let own = parent_ns;
        if !exposed.contains(own) {
            warn_skipped(
                "Method",
                &method.id,
                own,
                "未在该端点 namespace_uris 中暴露",
            );
            continue;
        }
        if !exposed.contains(parent_ns) || !exposed.contains(target_ns) {
            warn_skipped(
                "Method",
                &method.id,
                own,
                "的父对象或目标点位 namespace 未暴露",
            );
            continue;
        }
        if own != parent_ns || own != target_ns {
            bail!(
                "端点 {endpoint_id}: Method {} 的 namespace {own} 必须与父对象 {}（{parent_ns}）和目标点位 {}（{target_ns}）一致",
                method.id,
                method.parent,
                method.target
            );
        }
    }

    for view in &points.views {
        let own = view.namespace.as_deref().unwrap_or(primary);
        if !exposed.contains(own) {
            warn_skipped("View", &view.id, own, "未在该端点 namespace_uris 中暴露");
            continue;
        }
        for target in &view.nodes {
            let Some(target_ns) = object_ns
                .get(target.as_str())
                .or_else(|| point_ns.get(target.as_str()))
                .copied()
            else {
                bail!(
                    "端点 {endpoint_id}: View {} 引用了不存在的节点 {target}",
                    view.id
                );
            };
            if !exposed.contains(target_ns) {
                warn_skipped(
                    "View",
                    &view.id,
                    own,
                    &format!("的目标节点 {target} 的 namespace {target_ns} 未暴露"),
                );
                continue;
            }
            if own != target_ns {
                bail!(
                    "端点 {endpoint_id}: View {} 的 namespace {own} 与目标节点 {target} 的 namespace {target_ns} 不一致",
                    view.id
                );
            }
        }
    }

    drop(warn_skipped);
    // 同一个节点可能既因自身暴露问题、又因父节点问题被跳过；warning 去重但保持顺序。
    let mut seen = HashSet::new();
    warnings.retain(|warning| seen.insert(warning.clone()));
    Ok(warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> PointsConfig {
        toml::from_str(toml).expect("测试 TOML 解析失败")
    }

    fn nested_points(parent_of_line: &str) -> String {
        format!(
            r#"[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[objects]]
id = "Line1"
parent = "{parent_of_line}"
browse_name = "Line1"
display_name = "Line 1"

[[points]]
id = "Temperature"
parent = "Line1"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_only"
"#
        )
    }

    #[test]
    fn stale_after_resolution_prefers_point_then_source_then_global() {
        let base = nested_points("Plant");
        let plain = parse(&base);
        let point = &plain.points[0];
        assert_eq!(point.stale_after_ms, None);
        assert_eq!(
            point.resolve_stale_after_ms(None),
            crate::DEFAULT_STALE_AFTER_MS,
            "全部缺省时应回退默认 10 秒"
        );
        assert_eq!(
            point.resolve_stale_after_ms(Some(7_000)),
            7_000,
            "未配置点位/数据源阈值时应使用全局 reliability 阈值"
        );

        let source_only = parse(&format!(
            "{base}\n[points.modbus]\naddress = 0\nstale_after_ms = 2500\n"
        ));
        let point = &source_only.points[0];
        assert_eq!(
            point.resolve_stale_after_ms(Some(7_000)),
            2_500,
            "数据源配置应覆盖全局阈值"
        );

        let point_override = parse(&format!(
            "{base}stale_after_ms = 1500\n[points.modbus]\naddress = 0\nstale_after_ms = 2500\n"
        ));
        let point = &point_override.points[0];
        assert_eq!(
            point.resolve_stale_after_ms(Some(7_000)),
            1_500,
            "点位配置应覆盖数据源配置"
        );
        validate_points(&point_override).expect("合法阈值配置应通过校验");

        let dtsp_only = parse(&format!(
            "{base}\n[points.dtsp]\nid = \"line.temperature\"\nstale_after_ms = 3200\n"
        ));
        assert_eq!(
            dtsp_only.points[0].resolve_stale_after_ms(Some(7_000)),
            3_200,
            "DTSP 数据源块也应提供阈值"
        );
        validate_points(&dtsp_only).expect("合法 DTSP 阈值配置应通过校验");
    }

    #[test]
    fn stale_after_validates_zero_and_oversized_values() {
        let base = nested_points("Plant");
        let zero = parse(&format!("{base}stale_after_ms = 0\n"));
        let error = validate_points(&zero).expect_err("0 阈值为非法配置");
        assert!(
            error.to_string().contains("stale_after_ms 必须大于 0"),
            "{error}"
        );

        let max = crate::MAX_STALE_AFTER_MS;
        let oversized = parse(&format!("{base}stale_after_ms = {}\n", max + 1));
        let error = validate_points(&oversized).expect_err("超过上限的阈值应报错");
        assert!(
            error.to_string().contains("不能超过") && error.to_string().contains("7 天"),
            "{error}"
        );

        let boundary = parse(&format!("{base}stale_after_ms = {max}\n"));
        validate_points(&boundary).expect("上限值本身应允许");

        let source_zero = parse(&format!(
            "{base}\n[points.modbus]\naddress = 0\nstale_after_ms = 0\n"
        ));
        let error = validate_points(&source_zero).expect_err("数据源块 0 阈值应报错");
        assert!(
            error
                .to_string()
                .contains("modbus.stale_after_ms 必须大于 0"),
            "{error}"
        );

        let dtsp_oversized = parse(&format!(
            "{base}\n[points.dtsp]\nid = \"line.temperature\"\nstale_after_ms = {}\n",
            max + 1
        ));
        let error = validate_points(&dtsp_oversized).expect_err("DTSP 阈值过大应报错");
        assert!(error.to_string().contains("dtsp.stale_after_ms"), "{error}");

        let simulation_zero = parse(&format!(
            r#"{base}
[points.simulation]
enabled = false
interval_ms = 1000
mode = "increment"
step = 0.5
min = 0.0
max = 100.0
stale_after_ms = 0
"#
        ));
        let error = validate_points(&simulation_zero).expect_err("模拟源块 0 阈值应报错");
        assert!(
            error
                .to_string()
                .contains("simulation.stale_after_ms 必须大于 0"),
            "{error}"
        );
    }

    #[test]
    fn struct_field_stale_after_ms_expands_to_child_point() {
        let config = parse(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Motor"
parent = "Process"
browse_name = "Motor"
display_name = "Motor"
data_type = "struct"
access = "read_only"

[[points.struct.fields]]
id = "Speed"
display_name = "Speed"
data_type = "double"
initial_value = 1.0
access = "read_only"
stale_after_ms = 1234
"#,
        );
        let expanded = config.expand_structs().expect("结构体应能展开");
        validate_points(&expanded).expect("展开后的字段阈值应合法");
        let speed = expanded
            .points
            .iter()
            .find(|point| point.id == "Motor.Speed")
            .expect("应展开出 Motor.Speed");
        assert_eq!(speed.stale_after_ms, Some(1234));
        assert_eq!(speed.resolve_stale_after_ms(Some(9_000)), 1234);
    }

    #[test]
    fn views_require_existing_unique_targets() {
        let valid = format!(
            "{}\n[[views]]\nid = \"DataAccess\"\nbrowse_name = \"DataAccess\"\ndisplay_name = \"Data Access\"\ndescription = \"常用点位\"\nnodes = [\"Temperature\"]",
            nested_points("Plant")
        );
        validate_points(&parse(&valid)).expect("合法 View 应通过");

        let missing = format!(
            "{}\n[[views]]\nid = \"DataAccess\"\ndisplay_name = \"Data Access\"\nnodes = [\"Missing\"]",
            nested_points("Plant")
        );
        let error = validate_points(&parse(&missing)).expect_err("不存在的引用应报错");
        assert!(error.to_string().contains("不存在的节点"), "{error}");

        let duplicate = format!(
            "{}\n[[views]]\nid = \"DataAccess\"\ndisplay_name = \"Data Access\"\nnodes = [\"Temperature\", \"Temperature\"]",
            nested_points("Plant")
        );
        let error = validate_points(&parse(&duplicate)).expect_err("重复引用应报错");
        assert!(error.to_string().contains("重复引用"), "{error}");

        let collision = format!(
            "{}\n[[views]]\nid = \"Temperature\"\ndisplay_name = \"Data Access\"\nnodes = [\"Temperature\"]",
            nested_points("Plant")
        );
        let error = validate_points(&parse(&collision)).expect_err("View ID 与点位重名应报错");
        assert!(error.to_string().contains("节点 ID 重复"), "{error}");
    }

    #[test]
    fn nested_objects_are_valid() {
        validate_points(&parse(&nested_points("Plant"))).expect("分层对象应通过校验");
    }

    #[test]
    fn history_config_is_bounded() {
        let valid = format!(
            "{}\n[history]\nenabled = false\ncapacity = 64\nretention_secs = 3600\nsqlite_path = \"history.sqlite3\"",
            nested_points("Plant")
        );
        validate_points(&parse(&valid)).expect("合法 history 配置应通过");

        let zero_capacity = format!("{}\n[history]\ncapacity = 0", nested_points("Plant"));
        let error = validate_points(&parse(&zero_capacity)).expect_err("容量 0 应报错");
        assert!(error.to_string().contains("history.capacity"));

        let zero_retention = format!("{}\n[history]\nretention_secs = 0", nested_points("Plant"));
        let error = validate_points(&parse(&zero_retention)).expect_err("保留时长为 0 应报错");
        assert!(error.to_string().contains("history.retention_secs"));

        let blank_path = format!(
            "{}\n[history]\nsqlite_path = \"  \"",
            nested_points("Plant")
        );
        let error = validate_points(&parse(&blank_path)).expect_err("空白 SQLite 路径应报错");
        assert!(error.to_string().contains("history.sqlite_path"));

        let zero_interval = format!(
            "{}\n[history]\nsample_interval_ms = 0",
            nested_points("Plant")
        );
        let error = validate_points(&parse(&zero_interval)).expect_err("采样间隔为 0 应报错");
        assert!(error.to_string().contains("history.sample_interval_ms"));

        let zero_point_interval = format!("{}\nsample_interval_ms = 0", nested_points("Plant"));
        let error =
            validate_points(&parse(&zero_point_interval)).expect_err("点位采样间隔为 0 应报错");
        assert!(error.to_string().contains("sample_interval_ms"));

        let negative_deadband = format!("{}\ndeadband = -1.0", nested_points("Plant"));
        let error = validate_points(&parse(&negative_deadband)).expect_err("负死区应报错");
        assert!(error.to_string().contains("deadband"));
    }

    #[test]
    fn array_initial_values_are_validated() {
        let valid = format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Trend"
parent = "Line1"
browse_name = "Trend"
display_name = "趋势"
data_type = "double_array"
initial_value = [1.0, 2, 3.5]
access = "read_only"

[[points]]
id = "Counters"
parent = "Line1"
browse_name = "Counters"
display_name = "计数"
data_type = "int32_array"
initial_value = [1, 2, 3]
access = "read_only"
"#
        );
        validate_points(&parse(&valid)).expect("数组初始值应通过校验");

        let empty = format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Trend"
parent = "Line1"
browse_name = "Trend"
display_name = "趋势"
data_type = "double_array"
initial_value = []
access = "read_only"
"#
        );
        let error = validate_points(&parse(&empty)).expect_err("空数组应报错");
        assert!(error.to_string().contains("不能为空数组"), "{error}");

        let wrong_type = format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Counters"
parent = "Line1"
browse_name = "Counters"
display_name = "计数"
data_type = "int32_array"
initial_value = [1.5]
access = "read_only"
"#
        );
        let error = validate_points(&parse(&wrong_type)).expect_err("非整数元素应报错");
        assert!(error.to_string().contains("必须是整数"), "{error}");
    }

    #[test]
    fn scalar_point_requires_initial_value() {
        let missing = format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "NoValue"
parent = "Line1"
browse_name = "NoValue"
display_name = "无初值"
data_type = "double"
access = "read_only"
"#
        );
        let error = validate_points(&parse(&missing)).expect_err("缺少初始值应报错");
        assert!(error.to_string().contains("缺少 initial_value"), "{error}");
    }

    #[test]
    fn modbus_double_on_bit_register_is_rejected() {
        let config = parse(&format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Pressure"
parent = "Line1"
browse_name = "Pressure"
display_name = "压力"
data_type = "double"
initial_value = 0.0
access = "read_only"

[points.modbus]
register = "coil"
address = 7
raw = "bool"
"#
        ));
        let error = validate_points(&config).expect_err("double 落在位区应报错");
        assert!(error.to_string().contains("boolean"), "{error}");
    }

    #[test]
    fn struct_points_expand_into_object_and_fields() {
        let config = parse(&format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Motor"
parent = "Line1"
browse_name = "Motor"
display_name = "电机"
data_type = "struct"
access = "read_only"

[[points.struct.fields]]
id = "Speed"
display_name = "转速"
data_type = "double"
initial_value = 1500.0
access = "read_write"

[[points.struct.fields]]
id = "Running"
display_name = "运行"
data_type = "boolean"
initial_value = true
access = "read_only"
"#
        ));
        let expanded = config.expand_structs().expect("结构体应能展开");

        validate_points(&expanded).expect("展开后的配置应通过校验");

        assert!(
            expanded.objects.iter().any(|object| object.id == "Motor"),
            "结构体应生成同名对象"
        );
        assert!(
            !expanded
                .points
                .iter()
                .any(|point| point.data_type == PointDataType::Struct),
            "展开后不应残留结构体点位"
        );

        let speed = expanded
            .points
            .iter()
            .find(|point| point.id == "Motor.Speed")
            .expect("字段应展开为子点位");
        assert_eq!(speed.parent, "Motor");
        assert_eq!(speed.data_type, PointDataType::Double);
        assert_eq!(speed.display_name, "转速");
    }

    #[test]
    fn struct_requires_fields_and_respects_field_rules() {
        let no_fields = parse(&format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Motor"
parent = "Line1"
browse_name = "Motor"
display_name = "电机"
data_type = "struct"
access = "read_only"
"#
        ));
        let error = no_fields.expand_structs().expect_err("缺少 fields 应报错");
        assert!(error.contains("结构体"), "{error}");

        let nested = parse(&format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Motor"
parent = "Line1"
browse_name = "Motor"
display_name = "电机"
data_type = "struct"
access = "read_only"

[[points.struct.fields]]
id = "Inner"
data_type = "struct"
initial_value = 0
access = "read_only"
"#
        ));
        let error = nested.expand_structs().expect_err("嵌套结构体应报错");
        assert!(error.contains("不支持嵌套"), "{error}");

        let with_value = parse(&format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Motor"
parent = "Line1"
browse_name = "Motor"
display_name = "电机"
data_type = "struct"
initial_value = 0
access = "read_only"

[[points.struct.fields]]
id = "Speed"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#
        ));
        let error = with_value
            .expand_structs()
            .expect_err("结构体自带 initial_value 应报错");
        assert!(error.contains("initial_value"), "{error}");
    }

    #[test]
    fn limits_range_is_validated() {
        let valid = format!(
            "{}
[points.limits]
min = 0.0
max = 100.0
",
            nested_points("Plant")
        );
        validate_points(&parse(&valid)).expect("合法 limits 应通过校验");

        let invalid = format!(
            "{}
[points.limits]
min = 100.0
max = 0.0
",
            nested_points("Plant")
        );
        let error = validate_points(&parse(&invalid)).expect_err("min > max 应报错");
        assert!(error.to_string().contains("limits 参数无效"));
    }

    #[test]
    fn limits_support_int32_int64_but_not_other_types() {
        let boolean_limits = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "PumpRunning"
parent = "Process"
browse_name = "PumpRunning"
display_name = "PumpRunning"
data_type = "boolean"
initial_value = false
access = "read_write"

[points.limits]
min = 0.0
max = 1.0
"#;
        let error = validate_points(&parse(boolean_limits)).expect_err("Boolean 不支持 limits");
        assert!(
            error.to_string().contains("只支持 Double / Int32 / Int64"),
            "{error}"
        );

        let int_config = |data_type: &str, min: &str, max: &str| {
            parse(&format!(
                r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Level"
parent = "Process"
browse_name = "Level"
display_name = "Level"
data_type = "{data_type}"
initial_value = 0
access = "read_write"

[points.limits]
min = {min}
max = {max}
"#
            ))
        };

        validate_points(&int_config("int32", "0", "100")).expect("int32 整数 limits 应通过");
        validate_points(&int_config("int64", "0", "100")).expect("int64 整数 limits 应通过");

        let error = validate_points(&int_config("int32", "0.5", "100"))
            .expect_err("int32 小数 limits 应报错");
        assert!(error.to_string().contains("必须是整数"), "{error}");

        let error = validate_points(&int_config("int32", "0", "5000000000"))
            .expect_err("超出 Int32 范围应报错");
        assert!(error.to_string().contains("超出 Int32 范围"), "{error}");

        let error = validate_points(&int_config("int64", "0", "10000000000000000"))
            .expect_err("超出 ±2^53 应报错");
        assert!(error.to_string().contains("±2^53"), "{error}");
    }

    #[test]
    fn missing_parent_is_rejected() {
        let error =
            validate_points(&parse(&nested_points("Missing"))).expect_err("父对象不存在时应报错");
        assert!(error.to_string().contains("不存在的父对象"));
    }

    #[test]
    fn parent_cycle_is_rejected() {
        let config = parse(
            r#"[[objects]]
id = "A"
parent = "B"
browse_name = "A"
display_name = "A"

[[objects]]
id = "B"
parent = "A"
browse_name = "B"
display_name = "B"
"#,
        );
        let error = validate_points(&config).expect_err("父子环应报错");
        assert!(error.to_string().contains("循环依赖"));
    }

    #[test]
    fn self_parent_is_rejected() {
        let config = parse(
            r#"[[objects]]
id = "A"
parent = "A"
browse_name = "A"
display_name = "A"
"#,
        );
        let error = validate_points(&config).expect_err("parent 指向自己应报错");
        assert!(error.to_string().contains("不能指向自己"));
    }

    #[test]
    fn point_metadata_fields_are_validated() {
        let blank = nested_points("Plant").replace(
            "display_name = \"温度\"",
            "display_name = \"温度\"\ndescription = \"   \"",
        );
        let error = validate_points(&parse(&blank)).expect_err("空白 description 应报错");
        assert!(error.to_string().contains("description"));

        let long_unit = "x".repeat(33);
        let overlong = nested_points("Plant").replace(
            "display_name = \"温度\"",
            &format!("display_name = \"温度\"\nengineering_unit = \"{long_unit}\""),
        );
        let error = validate_points(&parse(&overlong)).expect_err("超长 engineering_unit 应报错");
        assert!(error.to_string().contains("engineering_unit"));

        let valid = nested_points("Plant").replace(
            "display_name = \"温度\"",
            "display_name = \"温度\"\ndescription = \"入口温度\"\npoint_kind = \"telemetry\"\nengineering_unit = \"°C\"",
        );
        validate_points(&parse(&valid)).expect("完整元数据应通过校验");

        // 结构体字段同样承载元数据。
        let structured = format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Motor"
parent = "Line1"
browse_name = "Motor"
display_name = "电机"
data_type = "struct"
access = "read_only"

[[points.struct.fields]]
id = "Speed"
display_name = "转速"
description = "电机转速"
point_kind = "telemetry"
engineering_unit = "rpm"
data_type = "double"
initial_value = 1500.0
access = "read_write"
"#
        );
        let expanded = parse(&structured)
            .expand_structs()
            .expect("结构体点位应可展开");
        validate_points(&expanded).expect("结构体字段元数据应通过校验");
        let field = expanded
            .points
            .iter()
            .find(|point| point.id == "Motor.Speed")
            .expect("结构体字段应展开");
        assert_eq!(field.engineering_unit.as_deref(), Some("rpm"));
        assert_eq!(field.point_kind, crate::PointKind::Telemetry);
    }

    #[test]
    fn io_type_accepts_only_ai_ao_di_do() {
        for (raw, expected, data_type, initial) in [
            ("ai", crate::PointIoType::Ai, "double", "25.0"),
            ("ao", crate::PointIoType::Ao, "double", "25.0"),
            ("di", crate::PointIoType::Di, "boolean", "true"),
            ("do", crate::PointIoType::Do, "boolean", "false"),
        ] {
            let config = nested_points("Plant")
                .replace(
                    "display_name = \"温度\"",
                    &format!("display_name = \"温度\"\nio_type = \"{raw}\""),
                )
                .replace(
                    "data_type = \"double\"",
                    &format!("data_type = \"{data_type}\""),
                )
                .replace(
                    "initial_value = 25.0",
                    &format!("initial_value = {initial}"),
                );
            let parsed = parse(&config);
            validate_points(&parsed).expect("io_type 枚举值应通过校验");
            assert_eq!(parsed.points[0].io_type, Some(expected));
        }

        let invalid = nested_points("Plant").replace(
            "display_name = \"温度\"",
            "display_name = \"温度\"\nio_type = \"analog\"",
        );
        assert!(
            toml::from_str::<PointsConfig>(&invalid).is_err(),
            "未定义的 io_type 应在解析阶段被拒绝"
        );
    }

    /// 构造单点位配置（用于 io_type / 工程范围校验测试）。
    fn single_signal(io_type: Option<&str>, data_type: &str, initial_value: &str) -> String {
        let io_line = io_type.map_or_else(String::new, |io| format!("io_type = \"{io}\"\n"));
        format!(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Signal"
parent = "Process"
browse_name = "Signal"
display_name = "Signal"
{io_line}data_type = "{data_type}"
initial_value = {initial_value}
access = "read_write"
"#
        )
    }

    #[test]
    fn io_type_data_type_compatibility_accepts_extended_combinations() {
        let mut cases = vec![
            ("ai", "double", "25.0"),
            ("ao", "double", "25.0"),
            ("di", "boolean", "true"),
            ("do", "boolean", "false"),
            // 合理的工业扩展：模拟量支持整数与数值数组，开关量支持位/字状态与多态离散量。
            ("ai", "int32", "12"),
            ("ao", "int64", "34"),
            ("ai", "double_array", "[1.0, 2.0]"),
            ("ao", "int32_array", "[1, 2]"),
            ("di", "int32", "1"),
            ("do", "int64", "0"),
            ("di", "int32_array", "[1, 0]"),
        ];
        for (io_type, data_type, initial) in cases.drain(..) {
            let config = single_signal(Some(io_type), data_type, initial);
            validate_points(&parse(&config))
                .unwrap_or_else(|error| panic!("{io_type} + {data_type} 应兼容: {error}"));
        }

        let enum_config = format!(
            "{}{}",
            single_signal(Some("di"), "enum", "\"Idle\"").replace(
                "access = \"read_write\"",
                "enum_type = \"Mode\"\naccess = \"read_write\""
            ),
            r#"
[[enums]]
id = "Mode"
display_name = "模式"
variants = [ { name = "Idle", value = 0 }, { name = "Run", value = 1 } ]
"#
        );
        validate_points(&parse(&enum_config)).expect("DI + Enum 应兼容");
    }

    #[test]
    fn io_type_data_type_compatibility_rejects_invalid_combinations() {
        let cases = [
            ("di", "double", "0.0"),
            ("do", "double", "1.0"),
            ("ai", "boolean", "true"),
            ("ao", "boolean", "false"),
            ("ai", "string", "\"text\""),
            ("do", "string", "\"text\""),
            ("di", "double_array", "[1.0]"),
            ("ai", "int32_array_invalid", "0"),
        ];
        for (io_type, data_type, initial) in cases {
            if data_type == "int32_array_invalid" {
                continue;
            }
            let config = single_signal(Some(io_type), data_type, initial);
            let error = validate_points(&parse(&config))
                .expect_err(&format!("{io_type} + {data_type} 应被拒绝"));
            assert!(
                error.to_string().contains("不兼容"),
                "错误信息应说明不兼容: {error}"
            );
        }

        // Enum 对模拟量不兼容。
        let analog_enum = format!(
            "{}{}",
            single_signal(Some("ai"), "enum", "\"Idle\"").replace(
                "access = \"read_write\"",
                "enum_type = \"Mode\"\naccess = \"read_write\""
            ),
            r#"
[[enums]]
id = "Mode"
display_name = "模式"
variants = [ { name = "Idle", value = 0 } ]
"#
        );
        let error = validate_points(&parse(&analog_enum)).expect_err("AI + Enum 应被拒绝");
        assert!(error.to_string().contains("不兼容"), "{error}");

        // Structure 不与任何 IoType 兼容（结构字段各自声明 io_type）。
        for io_type in ["ai", "ao", "di", "do"] {
            let structure = STRUCTURE_POINTS.replace(
                "data_type = \"structure\"",
                &format!("io_type = \"{io_type}\"\ndata_type = \"structure\""),
            );
            let error =
                validate_points(&parse(&structure)).expect_err("Structure + IoType 应被拒绝");
            assert!(error.to_string().contains("不兼容"), "{error}");
        }

        // Struct 父条目展开后，字段继承/自声明的 io_type 仍需通过矩阵校验。
        let bad_struct_field = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Tank"
parent = "Process"
browse_name = "Tank"
display_name = "Tank"
data_type = "struct"
access = "read_only"

[[points.struct.fields]]
id = "Running"
io_type = "ai"
data_type = "boolean"
initial_value = true
access = "read_only"
"#;
        let expanded = parse(bad_struct_field)
            .expand_structs()
            .expect("结构体点位应可展开");
        let error = validate_points(&expanded).expect_err("Struct 字段 AI + Boolean 应被拒绝");
        assert!(error.to_string().contains("不兼容"), "{error}");
    }

    #[test]
    fn engineering_range_and_write_limits_are_separate_and_typed() {
        let base = |extra: &str| -> String {
            format!(
                r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_write"
{extra}
"#
            )
        };

        let valid = base(
            r#"[points.engineering_range]
low = 0.0
high = 200.0

[points.write_limits]
min = 0.0
max = 150.0
"#,
        );
        let parsed = parse(&valid);
        validate_points(&parsed).expect("独立工程量程与写入限制应通过校验");
        let point = &parsed.points[0];
        assert_eq!(
            point.effective_engineering_range(),
            Some(crate::EngineeringRange::new(0.0, 200.0))
        );
        assert_eq!(
            point.effective_write_limits(),
            Some(crate::WriteLimits::new(0.0, 150.0))
        );

        for invalid_range in [
            "[points.engineering_range]
low = 10.0
high = 5.0
",
            "[points.engineering_range]
low = -inf
high = 5.0
",
            "[points.write_limits]
min = 10.0
max = 5.0
",
            "[points.write_limits]
min = 0.0
max = inf
",
        ] {
            let error =
                validate_points(&parse(&base(invalid_range))).expect_err("非法范围应被拒绝");
            assert!(
                error.to_string().contains("参数无效"),
                "错误信息应指出参数无效: {error}"
            );
        }

        // 非数值标量类型不支持工程量程/写入限制。
        for extra in [
            "[points.engineering_range]
low = 0.0
high = 1.0
",
            "[points.write_limits]
min = 0.0
max = 1.0
",
        ] {
            let boolean = format!(
                r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Running"
parent = "Process"
browse_name = "Running"
display_name = "运行"
data_type = "boolean"
initial_value = true
access = "read_write"
{extra}
"#
            );
            let error =
                validate_points(&parse(&boolean)).expect_err("Boolean 不应接受数值范围配置");
            assert!(
                error.to_string().contains("只支持 Double / Int32 / Int64"),
                "{error}"
            );
        }

        // 整数类型写入限制必须为整数且不超范围。
        let int32_bad = single_signal(None, "int32", "0").replace(
            "access = \"read_write\"",
            "access = \"read_write\"\n\n[points.write_limits]\nmin = 0.5\nmax = 10.0",
        );
        assert!(
            validate_points(&parse(&int32_bad))
                .expect_err("int32 小数上限应报错")
                .to_string()
                .contains("必须是整数")
        );
    }

    #[test]
    fn legacy_limits_maps_to_both_range_and_write_limits_and_rejects_mixing() {
        let legacy = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_write"

[points.limits]
min = 0.0
max = 100.0
"#;
        let parsed = parse(legacy);
        validate_points(&parsed).expect("旧 limits 配置仍应可加载");
        let point = &parsed.points[0];
        assert!(point.uses_legacy_limits());
        assert_eq!(
            point.effective_engineering_range(),
            Some(crate::EngineeringRange::new(0.0, 100.0)),
            "旧 limits 必须映射为工程量程，保持 EURange 语义"
        );
        assert_eq!(
            point.effective_write_limits(),
            Some(crate::WriteLimits::new(0.0, 100.0)),
            "旧 limits 必须映射为写入限制，保持写入校验语义"
        );

        let mixed = legacy.replace(
            "max = 100.0",
            "max = 100.0

[points.write_limits]
min = 0.0
max = 80.0",
        );
        let error = validate_points(&parse(&mixed)).expect_err("limits 与新字段不得混用");
        assert!(error.to_string().contains("不能与"), "{error}");

        let mixed_range = legacy.replace(
            "max = 100.0",
            "max = 100.0

[points.engineering_range]
low = 0.0
high = 100.0",
        );
        assert!(validate_points(&parse(&mixed_range)).is_err());
    }

    #[test]
    fn engineering_unit_id_requires_unit_and_is_non_negative() {
        let orphan = nested_points("Plant").replace(
            "display_name = \"温度\"",
            "display_name = \"温度\"\nengineering_unit_id = 4408652",
        );
        let error = validate_points(&parse(&orphan)).expect_err("缺 engineering_unit 时应报错");
        assert!(error.to_string().contains("engineering_unit_id"), "{error}");

        let negative = nested_points("Plant").replace(
            "display_name = \"温度\"",
            "display_name = \"温度\"\nengineering_unit = \"°C\"\nengineering_unit_id = -1",
        );
        let error = validate_points(&parse(&negative)).expect_err("负数 unitId 应报错");
        assert!(error.to_string().contains("engineering_unit_id"), "{error}");

        let valid = nested_points("Plant").replace(
            "display_name = \"温度\"",
            "display_name = \"温度\"\nengineering_unit = \"°C\"\nengineering_unit_id = 4408652",
        );
        validate_points(&parse(&valid)).expect("带 UNECE 码的单位应通过校验");

        // 结构体字段展开后同样保留 engineering_unit_id。
        let structured = format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Motor"
parent = "Line1"
browse_name = "Motor"
display_name = "电机"
data_type = "struct"
access = "read_only"

[[points.struct.fields]]
id = "Speed"
display_name = "转速"
engineering_unit = "rpm"
engineering_unit_id = 4408656
data_type = "double"
initial_value = 1500.0
access = "read_write"
"#
        );
        let expanded = parse(&structured)
            .expand_structs()
            .expect("结构体点位应可展开");
        validate_points(&expanded).expect("结构体字段单位码应通过校验");
        let field = expanded
            .points
            .iter()
            .find(|point| point.id == "Motor.Speed")
            .expect("结构体字段应展开");
        assert_eq!(field.engineering_unit_id, Some(4408656));
    }

    const ENUM_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Running", value = 1, display_name = "运行" },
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
"#;

    #[test]
    fn enum_point_accepts_variant_name_or_value() {
        let config = parse(ENUM_POINTS);
        validate_points(&config).expect("合法枚举配置应通过校验");
        assert_eq!(config.enums.len(), 1);
        assert_eq!(config.enums[0].variants.len(), 2);

        let numeric = ENUM_POINTS.replace("initial_value = \"Idle\"", "initial_value = 1");
        validate_points(&parse(&numeric)).expect("整数初始值应通过校验");
    }

    #[test]
    fn enum_point_rejects_unknown_variant_and_missing_type() {
        let bad_value = ENUM_POINTS.replace("initial_value = \"Idle\"", "initial_value = \"Nope\"");
        let error = validate_points(&parse(&bad_value)).expect_err("未知变体名应报错");
        assert!(error.to_string().contains("Nope"), "{error}");

        let missing = ENUM_POINTS.replace("enum_type = \"ProcessMode\"\n", "");
        let error = validate_points(&parse(&missing)).expect_err("缺 enum_type 应报错");
        assert!(error.to_string().contains("enum_type"), "{error}");

        let unknown = ENUM_POINTS.replace("enum_type = \"ProcessMode\"", "enum_type = \"Nope\"");
        let error = validate_points(&parse(&unknown)).expect_err("未知 enum_type 应报错");
        assert!(error.to_string().contains("Nope"), "{error}");

        let stray = ENUM_POINTS.replace(
            "data_type = \"enum\"\nenum_type = \"ProcessMode\"\ninitial_value = \"Idle\"",
            "data_type = \"int32\"\nenum_type = \"ProcessMode\"\ninitial_value = 0",
        );
        let error = validate_points(&parse(&stray)).expect_err("非 enum 点位不应带 enum_type");
        assert!(error.to_string().contains("enum_type"), "{error}");
    }

    #[test]
    fn enum_point_accepts_modbus_integer_register_and_rejects_mismatches() {
        let with_modbus =
            format!("{ENUM_POINTS}\n[points.modbus]\nregister = \"holding\"\naddress = 100\n");
        validate_points(&parse(&with_modbus)).expect("枚举点位默认按 int32 寄存器绑定应通过");

        let with_i16 =
            with_modbus.replace("address = 100", "address = 100\nraw = \"i16\"\nscale = 1.0");
        validate_points(&parse(&with_i16)).expect("枚举点位允许 int16 原始寄存器编码");

        let with_f32 = with_modbus.replace("address = 100", "address = 100\nraw = \"f32\"");
        let error = validate_points(&parse(&with_f32)).expect_err("枚举点位不能用 f32 编码");
        assert!(error.to_string().contains("int32 / enum"), "{error}");

        let with_coil = with_modbus
            .replace("register = \"holding\"", "register = \"coil\"")
            .replace("address = 100", "address = 100\nraw = \"bool\"");
        let error = validate_points(&parse(&with_coil)).expect_err("枚举点位不能落在线圈区");
        assert!(error.to_string().contains("int32 / enum"), "{error}");
    }

    #[test]
    fn enum_definition_rejects_duplicates_and_id_collisions() {
        let duplicate_values = ENUM_POINTS.replace(
            "{ name = \"Running\", value = 1",
            "{ name = \"Running\", value = 0",
        );
        let error = validate_points(&parse(&duplicate_values)).expect_err("重复变体值应报错");
        assert!(error.to_string().contains("枚举"), "{error}");

        let duplicate_names = ENUM_POINTS.replace(
            "{ name = \"Running\", value = 1",
            "{ name = \"Idle\", value = 1",
        );
        let error = validate_points(&parse(&duplicate_names)).expect_err("重复变体名应报错");
        assert!(error.to_string().contains("枚举"), "{error}");

        let empty = ENUM_POINTS.replace("variants = [\n  { name = \"Idle\", value = 0 },\n  { name = \"Running\", value = 1, display_name = \"运行\" },\n]", "variants = []");
        let error = validate_points(&parse(&empty)).expect_err("空变体列表应报错");
        assert!(error.to_string().contains("variants"), "{error}");

        let collision = ENUM_POINTS.replace("id = \"ProcessMode\"", "id = \"Mode\"");
        let error = validate_points(&parse(&collision)).expect_err("枚举 ID 与点位 ID 冲突应报错");
        assert!(error.to_string().contains("节点 ID 重复"), "{error}");

        // 稀疏取值合法（服务端写 EnumValues；EnumStrings 只在 0..n-1 连续时写）。
        let sparse = ENUM_POINTS.replace(
            "{ name = \"Running\", value = 1, display_name = \"运行\" }",
            "{ name = \"Running\", value = 10, display_name = \"运行\" }",
        );
        let sparse_config = parse(&sparse);
        validate_points(&sparse_config).expect("稀疏枚举值应通过校验");
        let numeric = sparse.replace("initial_value = \"Idle\"", "initial_value = 10");
        validate_points(&parse(&numeric)).expect("稀疏取值按整数写初始值应通过校验");
        let bad_numeric = sparse.replace("initial_value = \"Idle\"", "initial_value = 5");
        let error = validate_points(&parse(&bad_numeric)).expect_err("未定义枚举值应报错");
        assert!(error.to_string().contains("没有值为 5 的变体"), "{error}");
    }

    #[test]
    fn enum_and_point_namespace_must_match() {
        let cross = ENUM_POINTS.replace(
            "[[enums]]\nid = \"ProcessMode\"",
            "[[enums]]\nid = \"ProcessMode\"\nnamespace = \"urn:other\"",
        );
        let config = parse(&cross);
        validate_points(&config).expect("points 自身无法解析默认主命名空间，交由端点校验");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("枚举与点位跨命名空间应报错");
        assert!(error.to_string().contains("枚举"), "{error}");
    }

    const TYPE_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[object_types]]
id = "TankType"
display_name = "储罐类型"
description = "带液位与温度的储罐"
super_type = "i=58"

[[variable_types]]
id = "TemperatureType"
display_name = "温度类型"
super_type = "i=63"
data_type = "double"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_only"
type_definition = "TemperatureType"
"#;

    #[test]
    fn type_definitions_and_references_validate() {
        let config = parse(TYPE_POINTS);
        validate_points(&config).expect("类型定义与点位引用应通过校验");
        assert_eq!(config.object_types.len(), 1);
        assert_eq!(config.variable_types.len(), 1);

        // 对象也可以引用配置内的 ObjectType。
        let with_object = format!(
            "{TYPE_POINTS}\n[[objects]]\nid = \"Tank1\"\nbrowse_name = \"Tank1\"\ndisplay_name = \"1 号罐\"\nparent = \"Process\"\ntype_definition = \"TankType\"\n"
        );
        validate_points(&parse(&with_object)).expect("对象引用自定义 ObjectType 应通过");

        // NodeId 文本仍然可用。
        let node_id_text = TYPE_POINTS.replace(
            "type_definition = \"TemperatureType\"",
            "type_definition = \"i=2368\"",
        );
        validate_points(&parse(&node_id_text)).expect("NodeId 文本 type_definition 应通过");

        // 字符串 NodeId 文本仍可指向配置内自定义 VariableType，并沿用同一数据类型约束。
        let node_id_custom = TYPE_POINTS.replace(
            "type_definition = \"TemperatureType\"",
            "type_definition = \"ns=2;s=TemperatureType\"",
        );
        validate_points(&parse(&node_id_custom))
            .expect("字符串 NodeId 指向配置内 VariableType 应通过");
    }

    #[test]
    fn variable_type_and_point_data_type_constraints_validate() {
        let incompatible_point = TYPE_POINTS.replace(
            "data_type = \"double\"\ninitial_value = 25.0",
            "data_type = \"int32\"\ninitial_value = 25",
        );
        let error = validate_points(&parse(&incompatible_point))
            .expect_err("点位数据类型与显式 VariableType 约束不兼容应报错");
        assert!(error.to_string().contains("类型定义"), "{error}");

        let incompatible_point_node_id = incompatible_point.replace(
            "type_definition = \"TemperatureType\"",
            "type_definition = \"ns=2;s=TemperatureType\"",
        );
        let error = validate_points(&parse(&incompatible_point_node_id))
            .expect_err("字符串 NodeId 指向自定义 VariableType 也应校验数据类型约束");
        assert!(error.to_string().contains("类型定义"), "{error}");

        let incompatible_hierarchy = TYPE_POINTS.replace(
            "id = \"TemperatureType\"\ndisplay_name = \"温度类型\"\nsuper_type = \"i=63\"\ndata_type = \"double\"",
            "id = \"BaseTempType\"\ndisplay_name = \"基础温度类型\"\nsuper_type = \"i=63\"\ndata_type = \"int32\"\n\n[[variable_types]]\nid = \"TemperatureType\"\ndisplay_name = \"温度类型\"\nsuper_type = \"BaseTempType\"\ndata_type = \"double\"",
        );
        let error = validate_points(&parse(&incompatible_hierarchy))
            .expect_err("子类型数据类型超出父类型范围应报错");
        assert!(error.to_string().contains("VariableType"), "{error}");
    }

    #[test]
    fn abstract_types_cannot_be_instantiated() {
        let abstract_object_type = TYPE_POINTS.replace(
            "id = \"TankType\"\ndisplay_name = \"储罐类型\"",
            "id = \"TankType\"\ndisplay_name = \"储罐类型\"\nis_abstract = true",
        );
        let with_object = format!(
            "{abstract_object_type}\n[[objects]]\nid = \"Tank1\"\nbrowse_name = \"Tank1\"\ndisplay_name = \"1 号罐\"\nparent = \"Process\"\ntype_definition = \"TankType\"\n"
        );
        let error =
            validate_points(&parse(&with_object)).expect_err("抽象 ObjectType 不应可实例化");
        assert!(error.to_string().contains("抽象 ObjectType"), "{error}");

        let with_object_node_id = with_object.replace(
            "type_definition = \"TankType\"",
            "type_definition = \"ns=2;s=TankType\"",
        );
        let error = validate_points(&parse(&with_object_node_id))
            .expect_err("字符串 NodeId 引用抽象 ObjectType 也不应可实例化");
        assert!(error.to_string().contains("抽象 ObjectType"), "{error}");

        let abstract_variable_type = TYPE_POINTS.replace(
            "super_type = \"i=63\"\ndata_type = \"double\"",
            "super_type = \"i=63\"\ndata_type = \"double\"\nis_abstract = true",
        );
        let error = validate_points(&parse(&abstract_variable_type))
            .expect_err("抽象 VariableType 不应可实例化");
        assert!(error.to_string().contains("抽象 VariableType"), "{error}");

        let abstract_variable_type_node_id = abstract_variable_type.replace(
            "type_definition = \"TemperatureType\"",
            "type_definition = \"ns=2;s=TemperatureType\"",
        );
        let error = validate_points(&parse(&abstract_variable_type_node_id))
            .expect_err("字符串 NodeId 引用抽象 VariableType 也不应可实例化");
        assert!(error.to_string().contains("抽象 VariableType"), "{error}");
    }

    #[test]
    fn type_definitions_reject_unknown_and_cross_kind_references() {
        let unknown_object = format!(
            "{TYPE_POINTS}\n[[objects]]\nid = \"Tank1\"\nbrowse_name = \"Tank1\"\ndisplay_name = \"1 号罐\"\nparent = \"Process\"\ntype_definition = \"TankTypeX\"\n"
        );
        let error = validate_points(&parse(&unknown_object)).expect_err("未知 ObjectType 应报错");
        assert!(error.to_string().contains("不存在"), "{error}");

        // 点位引用 ObjectType（类型种类不匹配）同样视为不存在。
        let wrong_kind = TYPE_POINTS.replace(
            "type_definition = \"TemperatureType\"",
            "type_definition = \"TankType\"",
        );
        let error = validate_points(&parse(&wrong_kind)).expect_err("跨类型种类引用应报错");
        assert!(error.to_string().contains("不存在"), "{error}");

        let bad_super = TYPE_POINTS.replace("super_type = \"i=58\"", "super_type = \"BaseTank\"");
        let error = validate_points(&parse(&bad_super)).expect_err("非 NodeId super_type 应报错");
        assert!(error.to_string().contains("super_type"), "{error}");

        let unsupported_data_type = TYPE_POINTS.replace(
            "super_type = \"i=63\"\ndata_type = \"double\"",
            "super_type = \"i=63\"\ndata_type = \"struct\"",
        );
        let error = validate_points(&parse(&unsupported_data_type))
            .expect_err("VariableType 不支持 struct/枚举 data_type");
        assert!(error.to_string().contains("data_type"), "{error}");

        let collision = TYPE_POINTS.replace("id = \"TemperatureType\"", "id = \"Process\"");
        let error = validate_points(&parse(&collision)).expect_err("类型 ID 与对象 ID 冲突应报错");
        assert!(error.to_string().contains("节点 ID 重复"), "{error}");
    }

    const VARIABLE_TYPE_CUSTOM_DATA_TOML: &str = r#"
[[enums]]
id = "Mode"
display_name = "模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[struct_types]]
id = "PidParam"
display_name = "PID 参数"
fields = [
  { name = "Kp", data_type = "double" },
]

[[variable_types]]
id = "ModeType"
display_name = "模式类型"
data_type = "enum"
enum_type = "Mode"

[[variable_types]]
id = "ParamType"
display_name = "参数类型"
data_type = "structure"
struct_type = "PidParam"
"#;

    #[test]
    fn variable_type_data_type_supports_enum_and_structure() {
        let config = parse(VARIABLE_TYPE_CUSTOM_DATA_TOML);
        validate_points(&config).expect("VariableType 引用枚举/结构类型应通过校验");

        let missing_enum = VARIABLE_TYPE_CUSTOM_DATA_TOML.replace("enum_type = \"Mode\"\n", "");
        let error = validate_points(&parse(&missing_enum))
            .expect_err("枚举 VariableType 缺 enum_type 应报错");
        assert!(error.to_string().contains("必须配置 enum_type"), "{error}");

        let unknown_enum = VARIABLE_TYPE_CUSTOM_DATA_TOML
            .replace("enum_type = \"Mode\"", "enum_type = \"Missing\"");
        let error = validate_points(&parse(&unknown_enum)).expect_err("未知 enum_type 应报错");
        assert!(error.to_string().contains("不存在的枚举类型"), "{error}");

        let missing_struct = VARIABLE_TYPE_CUSTOM_DATA_TOML.replace(
            "data_type = \"structure\"\nstruct_type = \"PidParam\"",
            "data_type = \"structure\"",
        );
        let error = validate_points(&parse(&missing_struct))
            .expect_err("结构 VariableType 缺 struct_type 应报错");
        assert!(
            error.to_string().contains("必须配置 struct_type"),
            "{error}"
        );

        let unknown_struct = VARIABLE_TYPE_CUSTOM_DATA_TOML
            .replace("struct_type = \"PidParam\"", "struct_type = \"Missing\"");
        let error = validate_points(&parse(&unknown_struct)).expect_err("未知 struct_type 应报错");
        assert!(error.to_string().contains("不存在的结构类型"), "{error}");

        let stray_enum = VARIABLE_TYPE_CUSTOM_DATA_TOML.replace(
            "enum_type = \"Mode\"",
            "enum_type = \"Mode\"\nstruct_type = \"PidParam\"",
        );
        let error =
            validate_points(&parse(&stray_enum)).expect_err("enum VariableType 不应带 struct_type");
        assert!(error.to_string().contains("struct_type"), "{error}");

        let stray_struct = VARIABLE_TYPE_CUSTOM_DATA_TOML.replace(
            "data_type = \"structure\"\nstruct_type = \"PidParam\"",
            "data_type = \"structure\"\nenum_type = \"Mode\"\nstruct_type = \"PidParam\"",
        );
        let error = validate_points(&parse(&stray_struct))
            .expect_err("structure VariableType 不应带 enum_type");
        assert!(error.to_string().contains("enum_type"), "{error}");

        let plain_enum_ref = VARIABLE_TYPE_CUSTOM_DATA_TOML.replace(
            "display_name = \"参数类型\"\ndata_type = \"structure\"\nstruct_type = \"PidParam\"",
            "display_name = \"参数类型\"\ndata_type = \"double\"\nenum_type = \"Mode\"",
        );
        let error = validate_points(&parse(&plain_enum_ref))
            .expect_err("非 enum VariableType 不应带 enum_type");
        assert!(error.to_string().contains("才能配置 enum_type"), "{error}");

        let cross_enum = VARIABLE_TYPE_CUSTOM_DATA_TOML.replace(
            "id = \"ModeType\"\ndisplay_name = \"模式类型\"",
            "id = \"ModeType\"\nnamespace = \"urn:other\"\ndisplay_name = \"模式类型\"",
        );
        let config = parse(&cross_enum);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("VariableType 与其枚举类型跨 namespace 应报错");
        assert!(error.to_string().contains("枚举类型 Mode"), "{error}");

        let cross_struct = VARIABLE_TYPE_CUSTOM_DATA_TOML.replace(
            "id = \"ParamType\"\ndisplay_name = \"参数类型\"",
            "id = \"ParamType\"\nnamespace = \"urn:other\"\ndisplay_name = \"参数类型\"",
        );
        let config = parse(&cross_struct);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("VariableType 与其结构类型跨 namespace 应报错");
        assert!(error.to_string().contains("结构类型 PidParam"), "{error}");
    }

    #[test]
    fn type_reference_namespace_must_match() {
        let cross = TYPE_POINTS.replace(
            "[[variable_types]]\nid = \"TemperatureType\"",
            "[[variable_types]]\nid = \"TemperatureType\"\nnamespace = \"urn:other\"",
        );
        let config = parse(&cross);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("跨命名空间引用变量类型应报错");
        assert!(error.to_string().contains("变量类型"), "{error}");

        let cross_node_id = cross.replace(
            "type_definition = \"TemperatureType\"",
            "type_definition = \"ns=2;s=TemperatureType\"",
        );
        let config = parse(&cross_node_id);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("字符串 NodeId 引用配置内变量类型跨命名空间也应报错");
        assert!(error.to_string().contains("变量类型"), "{error}");

        let cross_super = r#"
[[variable_types]]
id = "BaseTemp"
display_name = "基础温度"
data_type = "double"

[[variable_types]]
id = "ChildTemp"
namespace = "urn:other"
display_name = "子温度"
super_type = "ns=2;s=BaseTemp"
data_type = "double"
"#;
        let config = parse(cross_super);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("字符串 NodeId 父类型跨命名空间应报错");
        assert!(error.to_string().contains("父类型 BaseTemp"), "{error}");

        let cross_object = r#"
[[object_types]]
id = "TankType"
display_name = "储罐类型"

[[objects]]
id = "Tank1"
namespace = "urn:other"
browse_name = "Tank1"
display_name = "1 号罐"
type_definition = "ns=2;s=TankType"
"#;
        let config = parse(cross_object);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("字符串 NodeId 对象类型跨命名空间应报错");
        assert!(error.to_string().contains("类型 TankType"), "{error}");

        let cross_object_super = r#"
[[object_types]]
id = "BaseTank"
display_name = "储罐基类"

[[object_types]]
id = "TankType"
namespace = "urn:other"
display_name = "储罐类型"
super_type = "ns=2;s=BaseTank"
"#;
        let config = parse(cross_object_super);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("字符串 NodeId 对象父类型跨命名空间应报错");
        assert!(error.to_string().contains("父类型 BaseTank"), "{error}");

        let cross_event_super = r#"
[[event_types]]
id = "BaseEvent"
display_name = "基础事件"
fields = [{ name = "CurrentValue", data_type = "double" }]

[[event_types]]
id = "ChildEvent"
namespace = "urn:other"
display_name = "子事件"
super_type = "ns=2;s=BaseEvent"
fields = []
"#;
        let config = parse(cross_event_super);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("字符串 NodeId 事件父类型跨命名空间应报错");
        assert!(error.to_string().contains("父类型 BaseEvent"), "{error}");

        let cross_struct_super = r#"
[[struct_types]]
id = "BaseParam"
display_name = "基础参数"
fields = [{ name = "Kp", data_type = "double" }]

[[struct_types]]
id = "ChildParam"
namespace = "urn:other"
display_name = "子参数"
super_type = "ns=2;s=BaseParam"
fields = [{ name = "Kp", data_type = "double" }]
"#;
        let config = parse(cross_struct_super);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("字符串 NodeId 结构父类型跨命名空间应报错");
        assert!(error.to_string().contains("父类型 BaseParam"), "{error}");
    }

    #[test]
    fn type_super_type_can_reference_configured_type_and_checks_cycles() {
        let valid = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[object_types]]
id = "BaseTank"
display_name = "储罐基类"

[[object_types]]
id = "TankType"
display_name = "储罐类型"
super_type = "BaseTank"

[[objects]]
id = "Tank1"
parent = "Process"
browse_name = "Tank1"
display_name = "1 号罐"
type_definition = "TankType"

[[variable_types]]
id = "BaseTemp"
display_name = "基础温度"
data_type = "double"

[[variable_types]]
id = "TempType"
display_name = "温度类型"
super_type = "BaseTemp"
"#;
        validate_points(&parse(valid)).expect("super_type 引用配置内类型应通过校验");

        let self_ref = valid.replace(
            "id = \"TankType\"\ndisplay_name = \"储罐类型\"\nsuper_type = \"BaseTank\"",
            "id = \"TankType\"\ndisplay_name = \"储罐类型\"\nsuper_type = \"TankType\"",
        );
        let error = validate_points(&parse(&self_ref)).expect_err("自引用应报错");
        assert!(error.to_string().contains("不能指向自身"), "{error}");

        let cycle = valid.replace(
            "id = \"BaseTank\"\ndisplay_name = \"储罐基类\"",
            "id = \"BaseTank\"\ndisplay_name = \"储罐基类\"\nsuper_type = \"TankType\"",
        );
        let error = validate_points(&parse(&cycle)).expect_err("循环 super_type 应报错");
        assert!(error.to_string().contains("循环依赖"), "{error}");

        let unknown = valid.replace("super_type = \"BaseTank\"", "super_type = \"NoSuch\"");
        let error = validate_points(&parse(&unknown)).expect_err("未知 super_type 应报错");
        assert!(error.to_string().contains("super_type"), "{error}");

        let object_string_ref = valid.replace(
            "id = \"TankType\"\ndisplay_name = \"储罐类型\"\nsuper_type = \"BaseTank\"",
            "id = \"TankType\"\ndisplay_name = \"储罐类型\"\nsuper_type = \"ns=2;s=BaseTank\"",
        );
        validate_points(&parse(&object_string_ref))
            .expect("字符串 NodeId super_type 映射配置内 ObjectType 应通过校验");

        let object_string_self = valid.replace(
            "id = \"TankType\"\ndisplay_name = \"储罐类型\"\nsuper_type = \"BaseTank\"",
            "id = \"TankType\"\ndisplay_name = \"储罐类型\"\nsuper_type = \"ns=2;s=TankType\"",
        );
        let error = validate_points(&parse(&object_string_self))
            .expect_err("对象字符串 NodeId 自引用应报错");
        assert!(error.to_string().contains("不能指向自身"), "{error}");

        let object_string_cycle = valid
            .replace(
                "id = \"BaseTank\"\ndisplay_name = \"储罐基类\"",
                "id = \"BaseTank\"\ndisplay_name = \"储罐基类\"\nsuper_type = \"ns=2;s=TankType\"",
            )
            .replace(
                "id = \"TankType\"\ndisplay_name = \"储罐类型\"\nsuper_type = \"BaseTank\"",
                "id = \"TankType\"\ndisplay_name = \"储罐类型\"\nsuper_type = \"ns=2;s=BaseTank\"",
            );
        let error = validate_points(&parse(&object_string_cycle))
            .expect_err("对象字符串 NodeId 循环 super_type 应报错");
        assert!(error.to_string().contains("循环依赖"), "{error}");

        let string_ref = valid.replace(
            "id = \"TempType\"\ndisplay_name = \"温度类型\"\nsuper_type = \"BaseTemp\"",
            "id = \"TempType\"\ndisplay_name = \"温度类型\"\nsuper_type = \"ns=2;s=BaseTemp\"",
        );
        validate_points(&parse(&string_ref))
            .expect("字符串 NodeId super_type 映射配置内 VariableType 应通过校验");

        let string_self = valid.replace(
            "id = \"TempType\"\ndisplay_name = \"温度类型\"\nsuper_type = \"BaseTemp\"",
            "id = \"TempType\"\ndisplay_name = \"温度类型\"\nsuper_type = \"ns=2;s=TempType\"",
        );
        let error = validate_points(&parse(&string_self)).expect_err("字符串 NodeId 自引用应报错");
        assert!(error.to_string().contains("不能指向自身"), "{error}");

        let string_cycle = valid
            .replace(
                "id = \"BaseTemp\"\ndisplay_name = \"基础温度\"",
                "id = \"BaseTemp\"\ndisplay_name = \"基础温度\"\nsuper_type = \"ns=2;s=TempType\"",
            )
            .replace(
                "id = \"TempType\"\ndisplay_name = \"温度类型\"\nsuper_type = \"BaseTemp\"",
                "id = \"TempType\"\ndisplay_name = \"温度类型\"\nsuper_type = \"ns=2;s=BaseTemp\"",
            );
        let error = validate_points(&parse(&string_cycle))
            .expect_err("字符串 NodeId 循环 super_type 应报错");
        assert!(error.to_string().contains("循环依赖"), "{error}");

        let chained_incompatible = r#"
[[variable_types]]
id = "BaseTemp"
display_name = "基础温度"
data_type = "double"

[[variable_types]]
id = "MidTemp"
display_name = "中间温度"
super_type = "ns=2;s=BaseTemp"
data_type = "double"

[[variable_types]]
id = "LeafTemp"
display_name = "叶子温度"
super_type = "MidTemp"
data_type = "int32"
"#;
        let error = validate_points(&parse(chained_incompatible))
            .expect_err("中间层为字符串 NodeId 时多级子类型的数据类型不兼容仍应报错");
        assert!(error.to_string().contains("不兼容"), "{error}");
    }

    #[test]
    fn type_members_are_validated() {
        let valid = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[struct_types]]
id = "PidParam"
display_name = "PID 参数"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "ProcessMode" },
]

[[object_types]]
id = "TankType"
display_name = "储罐类型"

[[object_types.members]]
browse_name = "Setpoint"
display_name = "设定值"
data_type = "double"
access = "read_write"
initial_value = 12.5

[[object_types.members]]
browse_name = "AlarmThreshold"
display_name = "报警阈值"
data_type = "double"
property = true
engineering_unit = "°C"
engineering_unit_id = 4408652

[[object_types.members]]
browse_name = "Mode"
display_name = "模式"
data_type = "enum"
enum_type = "ProcessMode"
initial_value = "Run"

[[object_types.members]]
browse_name = "Pid"
display_name = "PID 参数"
data_type = "structure"
struct_type = "PidParam"
initial_value = { Kp = 1.0, Mode = "Run" }
"#;
        validate_points(&parse(valid)).expect("合法成员声明（含枚举与结构成员）应通过校验");

        let duplicate = format!(
            "{valid}\n[[object_types.members]]\nbrowse_name = \"Setpoint\"\ndisplay_name = \"重复\"\ndata_type = \"double\"\n"
        );
        let error = validate_points(&parse(&duplicate)).expect_err("成员 BrowseName 重复应报错");
        assert!(error.to_string().contains("重复"), "{error}");

        let missing_enum = valid.replace(
            "data_type = \"enum\"\nenum_type = \"ProcessMode\"",
            "data_type = \"enum\"",
        );
        let error =
            validate_points(&parse(&missing_enum)).expect_err("enum 成员缺 enum_type 应报错");
        assert!(error.to_string().contains("必须配置 enum_type"), "{error}");

        let unknown_enum = valid.replace("enum_type = \"ProcessMode\"", "enum_type = \"Nope\"");
        let error = validate_points(&parse(&unknown_enum)).expect_err("未知枚举成员类型应报错");
        assert!(error.to_string().contains("不存在的枚举类型"), "{error}");

        let stray_enum = valid.replace(
            "data_type = \"double\"\naccess = \"read_write\"",
            "data_type = \"double\"\nenum_type = \"ProcessMode\"\naccess = \"read_write\"",
        );
        let error =
            validate_points(&parse(&stray_enum)).expect_err("非 enum 成员带 enum_type 应报错");
        assert!(
            error.to_string().contains("只有 data_type = \"enum\""),
            "{error}"
        );

        let struct_member = valid.replace(
            "data_type = \"double\"\naccess = \"read_write\"",
            "data_type = \"struct\"\naccess = \"read_write\"",
        );
        let error = validate_points(&parse(&struct_member)).expect_err("成员 struct 类型应报错");
        assert!(error.to_string().contains("不支持 struct"), "{error}");

        let missing_struct_type = valid.replace("struct_type = \"PidParam\"\n", "");
        let error = validate_points(&parse(&missing_struct_type))
            .expect_err("结构成员缺 struct_type 应报错");
        assert!(
            error.to_string().contains("必须配置 struct_type"),
            "{error}"
        );

        let unknown_struct_type =
            valid.replace("struct_type = \"PidParam\"", "struct_type = \"Missing\"");
        let error = validate_points(&parse(&unknown_struct_type))
            .expect_err("结构成员未知 struct_type 应报错");
        assert!(error.to_string().contains("不存在的结构类型"), "{error}");

        let stray_struct_type = valid.replace(
            "data_type = \"double\"\naccess = \"read_write\"",
            "data_type = \"double\"\nstruct_type = \"PidParam\"\naccess = \"read_write\"",
        );
        let error = validate_points(&parse(&stray_struct_type))
            .expect_err("非 structure 成员不应带 struct_type");
        assert!(
            error.to_string().contains("只有 data_type = \"structure\""),
            "{error}"
        );

        let bad_struct_initial = valid.replace(
            "initial_value = { Kp = 1.0, Mode = \"Run\" }",
            "initial_value = { Kp = 1.0 }",
        );
        let error =
            validate_points(&parse(&bad_struct_initial)).expect_err("结构成员初始值缺字段应报错");
        assert!(error.to_string().contains("缺少结构字段 Mode"), "{error}");

        // 结构成员引用的结构类型跨 namespace 时，端点校验应拒绝。
        let cross = valid.replace(
            "[[struct_types]]\nid = \"PidParam\"",
            "[[struct_types]]\nid = \"PidParam\"\nnamespace = \"urn:other\"",
        );
        let config = parse(&cross);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("结构成员跨 namespace 引用应报错");
        assert!(error.to_string().contains("结构类型 PidParam"), "{error}");

        let bad_double_initial = valid.replace("initial_value = 12.5", "initial_value = \"x\"");
        let error = validate_points(&parse(&bad_double_initial))
            .expect_err("Double 成员初始值类型错误应报错");
        assert!(
            error.to_string().contains("Double 初始值必须为数字"),
            "{error}"
        );

        let bad_enum_initial =
            valid.replace("initial_value = \"Run\"", "initial_value = \"Missing\"");
        let error =
            validate_points(&parse(&bad_enum_initial)).expect_err("枚举成员未知初始值变体应报错");
        assert!(
            error.to_string().contains("没有名为 Missing 的变体"),
            "{error}"
        );

        let orphan_unit_id = valid.replace(
            "engineering_unit = \"°C\"\nengineering_unit_id = 4408652",
            "engineering_unit_id = 4408652",
        );
        let error =
            validate_points(&parse(&orphan_unit_id)).expect_err("缺 engineering_unit 应报错");
        assert!(error.to_string().contains("engineering_unit_id"), "{error}");
    }

    const STRUCTURE_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[struct_types]]
id = "PidParam"
display_name = "PID 参数"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Enabled", data_type = "boolean" },
  { name = "Name", data_type = "string" },
]

[[points]]
id = "Pid"
parent = "Process"
browse_name = "Pid"
display_name = "PID"
data_type = "structure"
struct_type = "PidParam"
initial_value = { Kp = 1.0, Enabled = true, Name = "pid-1" }
access = "read_write"
"#;

    #[test]
    fn string_initial_values_reject_embedded_nul() {
        let point = format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Label"
parent = "Line1"
browse_name = "Label"
display_name = "标签"
data_type = "string"
initial_value = "bad\u0000label"
access = "read_write"
"#
        );
        let error = validate_points(&parse(&point)).expect_err("NUL 字符串点位应被拒绝");
        assert!(error.to_string().contains("NUL"), "{error}");

        let structure = STRUCTURE_POINTS.replace("Name = \"pid-1\"", "Name = \"pid\\u0000x\"");
        let error = validate_points(&parse(&structure)).expect_err("NUL 结构字段应被拒绝");
        assert!(error.to_string().contains("NUL"), "{error}");

        let member = r#"
[[object_types]]
id = "LabelType"
display_name = "标签类型"
members = [{ browse_name = "Text", display_name = "文本", data_type = "string", initial_value = "bad\u0000text" }]
"#;
        let error = validate_points(&parse(member)).expect_err("NUL 成员初始值应被拒绝");
        assert!(error.to_string().contains("NUL"), "{error}");
    }

    #[test]
    fn ua_node_text_fields_reject_embedded_nul() {
        let cases = [
            (
                "Object browse_name",
                nested_points("Plant")
                    .replace("browse_name = \"Plant\"", "browse_name = \"Pl\\u0000ant\""),
            ),
            (
                "Object display_name",
                nested_points("Plant").replace(
                    "display_name = \"Line 1\"",
                    "display_name = \"Line\\u00001\"",
                ),
            ),
            (
                "Point browse_name",
                nested_points("Plant").replace(
                    "browse_name = \"Temperature\"",
                    "browse_name = \"Temp\\u0000erature\"",
                ),
            ),
            (
                "Point display_name",
                nested_points("Plant")
                    .replace("display_name = \"温度\"", "display_name = \"温\\u0000度\""),
            ),
            (
                "Point engineering_unit",
                nested_points("Plant").replace(
                    "access = \"read_only\"",
                    "engineering_unit = \"\\u0000C\"\naccess = \"read_only\"",
                ),
            ),
            (
                "StructType 字段 name",
                STRUCTURE_POINTS.replace("name = \"Kp\"", "name = \"K\\u0000p\""),
            ),
            (
                "枚举变体 display_name",
                ENUM_POINTS.replace("display_name = \"运行\"", "display_name = \"运\\u0000行\""),
            ),
        ];
        for (label, toml) in cases {
            let error = validate_points(&parse(&toml))
                .expect_err(&format!("{label} 含 NUL 应被配置校验拒绝"));
            assert!(
                error.to_string().contains("NUL"),
                "{label}: 应报告 NUL，实际为 {error}"
            );
        }
    }

    #[test]
    fn struct_types_and_structure_points_validate() {
        validate_points(&parse(STRUCTURE_POINTS)).expect("合法 Structure 配置应通过校验");

        let missing_type = STRUCTURE_POINTS.replace("struct_type = \"PidParam\"\n", "");
        let error = validate_points(&parse(&missing_type)).expect_err("缺 struct_type 应报错");
        assert!(error.to_string().contains("struct_type"), "{error}");

        let unknown_type =
            STRUCTURE_POINTS.replace("struct_type = \"PidParam\"", "struct_type = \"Nope\"");
        let error = validate_points(&parse(&unknown_type)).expect_err("未知结构类型应报错");
        assert!(error.to_string().contains("Nope"), "{error}");

        let missing_field = STRUCTURE_POINTS.replace(
            "initial_value = { Kp = 1.0, Enabled = true, Name = \"pid-1\" }",
            "initial_value = { Kp = 1.0, Enabled = true }",
        );
        let error = validate_points(&parse(&missing_field)).expect_err("缺字段初始值应报错");
        assert!(error.to_string().contains("Name"), "{error}");

        let unknown_field = STRUCTURE_POINTS.replace(
            "initial_value = { Kp = 1.0, Enabled = true, Name = \"pid-1\" }",
            "initial_value = { Kp = 1.0, Enabled = true, Name = \"pid-1\", Extra = 1 }",
        );
        let error = validate_points(&parse(&unknown_field)).expect_err("未知字段应报错");
        assert!(error.to_string().contains("未知结构字段"), "{error}");

        let wrong_type = STRUCTURE_POINTS.replace("Kp = 1.0", "Kp = \"bad\"");
        let error = validate_points(&parse(&wrong_type)).expect_err("字段类型不符应报错");
        assert!(error.to_string().contains("Kp"), "{error}");

        let unsupported_field = STRUCTURE_POINTS.replace(
            "{ name = \"Name\", data_type = \"string\" }",
            "{ name = \"Name\", data_type = \"struct\" }",
        );
        let error =
            validate_points(&parse(&unsupported_field)).expect_err("结构 struct 字段应报错");
        assert!(error.to_string().contains("仅支持内置标量/数组"), "{error}");

        let collision = STRUCTURE_POINTS.replace("id = \"PidParam\"", "id = \"Pid\"");
        let error = validate_points(&parse(&collision)).expect_err("结构类型 ID 冲突应报错");
        assert!(error.to_string().contains("节点 ID 重复"), "{error}");

        let stray_struct_type = STRUCTURE_POINTS
            .replace("data_type = \"structure\"\nstruct_type = \"PidParam\"\ninitial_value = { Kp = 1.0, Enabled = true, Name = \"pid-1\" }", "data_type = \"int32\"\nstruct_type = \"PidParam\"\ninitial_value = 1");
        let error = validate_points(&parse(&stray_struct_type))
            .expect_err("非 structure 点位不应带 struct_type");
        assert!(error.to_string().contains("struct_type"), "{error}");
    }

    #[test]
    fn struct_array_fields_validate_values() {
        let array_config = STRUCTURE_POINTS
            .replace(
                "{ name = \"Name\", data_type = \"string\" },",
                "{ name = \"Name\", data_type = \"string\" },\n  { name = \"Curve\", data_type = \"double_array\" },\n  { name = \"Codes\", data_type = \"int32_array\" },",
            )
            .replace(
                "initial_value = { Kp = 1.0, Enabled = true, Name = \"pid-1\" }",
                "initial_value = { Kp = 1.0, Enabled = true, Name = \"pid-1\", Curve = [1.0, 2], Codes = [1, -2] }",
            );
        validate_points(&parse(&array_config)).expect("合法结构数组字段应通过校验");

        let cases = [
            ("Curve = \"bad\"", "Curve = [1.0, 2]", "必须是数字数组"),
            ("Curve = [1.0, \"x\"]", "Curve = [1.0, 2]", "元素必须是数字"),
            ("Codes = [1.5]", "Codes = [1, -2]", "元素必须是整数"),
            (
                "Codes = [1, 2147483648]",
                "Codes = [1, -2]",
                "超出 Int32 范围",
            ),
        ];
        for (bad, good, expected) in cases {
            let error = validate_points(&parse(&array_config.replace(good, bad)))
                .expect_err("非法结构数组字段初始值应报错");
            assert!(
                error.to_string().contains(expected),
                "期望包含 {expected}，实际为 {error}"
            );
        }
    }

    #[test]
    fn nested_structure_array_fields_validate_value_rank_and_initial_value() {
        let base = STRUCTURE_POINTS.replace(
            "{ name = \"Name\", data_type = \"string\" },",
            "{ name = \"Name\", data_type = \"string\" },\n  { name = \"Devices\", data_type = \"structure\", struct_type = \"InnerParam\", value_rank = 1 },",
        );
        let with_inner = format!(
            "{base}\n[[struct_types]]\nid = \"InnerParam\"\ndisplay_name = \"内层\"\nfields = [\n  {{ name = \"Gain\", data_type = \"double\" }},\n]\n"
        );
        let valid = with_inner.replace(
            "initial_value = { Kp = 1.0, Enabled = true, Name = \"pid-1\" }",
            "initial_value = { Kp = 1.0, Enabled = true, Name = \"pid-1\", Devices = [{ Gain = 1.5 }, { Gain = 2.0 }] }",
        );
        validate_points(&parse(&valid)).expect("合法嵌套结构数组字段应通过校验");

        let scalar_with_array = with_inner.replace(
            "initial_value = { Kp = 1.0, Enabled = true, Name = \"pid-1\" }",
            "initial_value = { Kp = 1.0, Enabled = true, Name = \"pid-1\", Devices = { Gain = 1.5 } }",
        );
        let error = validate_points(&parse(&scalar_with_array))
            .expect_err("value_rank = 1 但初始值不是数组应报错");
        assert!(error.to_string().contains("Devices"), "{error}");

        let invalid_rank = base.replace("value_rank = 1", "value_rank = 2");
        let error =
            validate_points(&parse(&invalid_rank)).expect_err("不支持的结构字段 value_rank 应报错");
        assert!(error.to_string().contains("value_rank"), "{error}");

        let scalar_field_rank = STRUCTURE_POINTS.replace(
            "{ name = \"Name\", data_type = \"string\" }",
            "{ name = \"Name\", data_type = \"string\", value_rank = 1 }",
        );
        let error = validate_points(&parse(&scalar_field_rank))
            .expect_err("非 structure 字段设置 value_rank 应报错");
        assert!(error.to_string().contains("value_rank"), "{error}");
    }

    #[test]
    fn optional_structure_fields_allow_omitted_initial_values() {
        let optional_config = STRUCTURE_POINTS
            .replace(
                "{ name = \"Name\", data_type = \"string\" }",
                "{ name = \"Name\", data_type = \"string\", optional = true }",
            )
            .replace(
                "initial_value = { Kp = 1.0, Enabled = true, Name = \"pid-1\" }",
                "initial_value = { Kp = 1.0, Enabled = true }",
            );
        validate_points(&parse(&optional_config)).expect("可选字段省略初始值应通过校验");

        let wrong_optional =
            optional_config.replace("Enabled = true }", "Enabled = true, Name = 42 }");
        let error =
            validate_points(&parse(&wrong_optional)).expect_err("可选字段提供错误类型初始值应报错");
        assert!(error.to_string().contains("Name"), "{error}");
    }

    #[test]
    fn struct_type_super_type_supports_configured_and_string_node_id_references() {
        let base = r#"
[[struct_types]]
id = "BaseParam"
display_name = "基础参数"
fields = [{ name = "Kp", data_type = "double" }]

[[struct_types]]
id = "ChildParam"
display_name = "子参数"
super_type = "SUPER"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Mode", data_type = "int32" },
]
"#;
        for super_type in ["BaseParam", "ns=2;s=BaseParam"] {
            let config = parse(&base.replace("SUPER", super_type));
            validate_points(&config)
                .unwrap_or_else(|error| panic!("super_type={super_type} 应通过校验: {error}"));
        }

        for super_type in ["ChildParam", "ns=2;s=ChildParam"] {
            let self_ref = base.replace("SUPER", super_type);
            let error = validate_points(&parse(&self_ref)).expect_err("StructType 自引用应报错");
            assert!(error.to_string().contains("指向自身"), "{error}");
        }

        let cycle = r#"
[[struct_types]]
id = "A"
display_name = "A"
super_type = "B"
fields = [{ name = "X", data_type = "int32" }]

[[struct_types]]
id = "B"
display_name = "B"
super_type = "ns=2;s=A"
fields = [{ name = "X", data_type = "int32" }]
"#;
        let error = validate_points(&parse(cycle)).expect_err("StructType 循环父类型应报错");
        assert!(error.to_string().contains("循环依赖"), "{error}");

        let unknown = base.replace("SUPER", "MissingParam");
        let error = validate_points(&parse(&unknown)).expect_err("未知 StructType 父类型应报错");
        assert!(error.to_string().contains("super_type"), "{error}");
    }

    const STRUCTURE_ENUM_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[struct_types]]
id = "ModeParam"
display_name = "模式参数"
fields = [
  { name = "Mode", data_type = "enum", enum_type = "ProcessMode" },
]

[[points]]
id = "ModeStruct"
parent = "Process"
browse_name = "ModeStruct"
display_name = "模式结构"
data_type = "structure"
struct_type = "ModeParam"
initial_value = { Mode = "Run" }
access = "read_write"
"#;

    #[test]
    fn structure_enum_fields_validate() {
        validate_points(&parse(STRUCTURE_ENUM_POINTS))
            .expect("结构枚举字段与变体名初始值应通过校验");
        let numeric = STRUCTURE_ENUM_POINTS.replace("Mode = \"Run\"", "Mode = 1");
        validate_points(&parse(&numeric)).expect("结构枚举字段整数初始值应通过校验");

        let invalid_variant = STRUCTURE_ENUM_POINTS.replace("Mode = \"Run\"", "Mode = \"Nope\"");
        let error = validate_points(&parse(&invalid_variant)).expect_err("未知枚举变体应报错");
        assert!(error.to_string().contains("没有名为 Nope"), "{error}");

        let missing_enum = STRUCTURE_ENUM_POINTS.replace(
            "{ name = \"Mode\", data_type = \"enum\", enum_type = \"ProcessMode\" }",
            "{ name = \"Mode\", data_type = \"enum\" }",
        );
        let error =
            validate_points(&parse(&missing_enum)).expect_err("结构枚举字段缺 enum_type 应报错");
        assert!(error.to_string().contains("必须配置 enum_type"), "{error}");

        let unknown_enum =
            STRUCTURE_ENUM_POINTS.replace("enum_type = \"ProcessMode\"", "enum_type = \"Missing\"");
        let error = validate_points(&parse(&unknown_enum)).expect_err("未知结构字段枚举类型应报错");
        assert!(error.to_string().contains("不存在的枚举类型"), "{error}");

        let stray_enum = STRUCTURE_ENUM_POINTS.replace(
            "{ name = \"Mode\", data_type = \"enum\", enum_type = \"ProcessMode\" }",
            "{ name = \"Mode\", data_type = \"int32\", enum_type = \"ProcessMode\" }",
        );
        let error =
            validate_points(&parse(&stray_enum)).expect_err("非 enum 结构字段不应带 enum_type");
        assert!(error.to_string().contains("才能配置 enum_type"), "{error}");

        let cross = STRUCTURE_ENUM_POINTS.replace(
            "[[struct_types]]\nid = \"ModeParam\"",
            "[[struct_types]]\nid = \"ModeParam\"\nnamespace = \"urn:other\"",
        );
        let config = parse(&cross);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("结构枚举字段跨 namespace 应报错");
        assert!(
            error.to_string().contains("枚举类型 ProcessMode"),
            "{error}"
        );
    }

    const NESTED_STRUCTURE_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[struct_types]]
id = "InnerParam"
display_name = "内层参数"
fields = [
  { name = "Threshold", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "ProcessMode" },
]

[[struct_types]]
id = "OuterParam"
display_name = "外层参数"
fields = [
  { name = "Enabled", data_type = "boolean" },
  { name = "Inner", data_type = "structure", struct_type = "InnerParam" },
]

[[points]]
id = "OuterStruct"
parent = "Process"
browse_name = "OuterStruct"
display_name = "外层结构"
data_type = "structure"
struct_type = "OuterParam"
initial_value = { Enabled = true, Inner = { Threshold = 1.5, Mode = "Run" } }
access = "read_write"
"#;

    #[test]
    fn nested_structure_fields_validate() {
        let config = parse(NESTED_STRUCTURE_POINTS);
        validate_points(&config).expect("合法嵌套结构配置应通过校验");

        let missing_nested_type = NESTED_STRUCTURE_POINTS.replace(
            "{ name = \"Inner\", data_type = \"structure\", struct_type = \"InnerParam\" }",
            "{ name = \"Inner\", data_type = \"structure\" }",
        );
        let error = validate_points(&parse(&missing_nested_type))
            .expect_err("嵌套结构字段缺 struct_type 应报错");
        assert!(
            error.to_string().contains("必须配置 struct_type"),
            "{error}"
        );

        let unknown_nested_type = NESTED_STRUCTURE_POINTS.replace(
            "{ name = \"Inner\", data_type = \"structure\", struct_type = \"InnerParam\" }",
            "{ name = \"Inner\", data_type = \"structure\", struct_type = \"Missing\" }",
        );
        let error =
            validate_points(&parse(&unknown_nested_type)).expect_err("未知嵌套结构类型应报错");
        assert!(error.to_string().contains("不存在的结构类型"), "{error}");

        let stray_enum = NESTED_STRUCTURE_POINTS.replace(
            "{ name = \"Inner\", data_type = \"structure\", struct_type = \"InnerParam\" }",
            "{ name = \"Inner\", data_type = \"structure\", enum_type = \"ProcessMode\", struct_type = \"InnerParam\" }",
        );
        let error =
            validate_points(&parse(&stray_enum)).expect_err("structure 字段不应带 enum_type");
        assert!(error.to_string().contains("不能配置 enum_type"), "{error}");

        let stray_struct = NESTED_STRUCTURE_POINTS.replace(
            "{ name = \"Mode\", data_type = \"enum\", enum_type = \"ProcessMode\" }",
            "{ name = \"Mode\", data_type = \"enum\", enum_type = \"ProcessMode\", struct_type = \"InnerParam\" }",
        );
        let error =
            validate_points(&parse(&stray_struct)).expect_err("enum 字段不应带 struct_type");
        assert!(
            error.to_string().contains("不能配置 struct_type"),
            "{error}"
        );

        let missing_initial_field = NESTED_STRUCTURE_POINTS.replace(
            "Inner = { Threshold = 1.5, Mode = \"Run\" }",
            "Inner = { Threshold = 1.5 }",
        );
        let error = validate_points(&parse(&missing_initial_field))
            .expect_err("嵌套结构初始值缺字段应报错");
        assert!(error.to_string().contains("Mode"), "{error}");

        let wrong_initial_type =
            NESTED_STRUCTURE_POINTS.replace("Threshold = 1.5", "Threshold = \"bad\"");
        let error = validate_points(&parse(&wrong_initial_type))
            .expect_err("嵌套结构初始值字段类型不符应报错");
        assert!(error.to_string().contains("Threshold"), "{error}");

        let cycle = r#"
[[struct_types]]
id = "A"
display_name = "A"
fields = [{ name = "B", data_type = "structure", struct_type = "B" }]

[[struct_types]]
id = "B"
display_name = "B"
fields = [{ name = "A", data_type = "structure", struct_type = "A" }]
"#;
        let error = validate_points(&parse(cycle)).expect_err("嵌套结构循环引用应报错");
        assert!(error.to_string().contains("循环引用"), "{error}");

        let self_cycle = r#"
[[struct_types]]
id = "Self"
display_name = "Self"
fields = [{ name = "Self", data_type = "structure", struct_type = "Self" }]
"#;
        let error = validate_points(&parse(self_cycle)).expect_err("嵌套结构自引用应报错");
        assert!(error.to_string().contains("循环引用"), "{error}");

        let cross = NESTED_STRUCTURE_POINTS
            .replace(
                "[[enums]]\nid = \"ProcessMode\"",
                "[[enums]]\nid = \"ProcessMode\"\nnamespace = \"urn:other\"",
            )
            .replace(
                "[[struct_types]]\nid = \"InnerParam\"",
                "[[struct_types]]\nid = \"InnerParam\"\nnamespace = \"urn:other\"",
            );
        let config = parse(&cross);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("嵌套结构字段跨 namespace 应报错");
        assert!(error.to_string().contains("结构类型 InnerParam"), "{error}");
    }

    #[test]
    fn structure_type_namespace_and_method_target_are_checked() {
        let cross = STRUCTURE_POINTS.replace(
            "[[struct_types]]\nid = \"PidParam\"",
            "[[struct_types]]\nid = \"PidParam\"\nnamespace = \"urn:other\"",
        );
        let config = parse(&cross);
        validate_points(&config).expect("points 校验不解析默认主命名空间");
        let error = validate_namespaces_for_endpoint(
            &config,
            &["urn:dtsp:opcua:lab".to_string(), "urn:other".to_string()],
            "opcua-main",
        )
        .expect_err("跨命名空间引用结构类型应报错");
        assert!(error.to_string().contains("结构类型"), "{error}");

        let method_fixed = format!(
            "{STRUCTURE_POINTS}\n[[methods]]\nid = \"SetPid\"\ndisplay_name = \"SetPid\"\nparent = \"Process\"\nrole = \"operator\"\ntarget = \"Pid\"\nvalue = 1\n"
        );
        let error =
            validate_points(&parse(&method_fixed)).expect_err("结构目标点位不支持固定 value");
        assert!(error.to_string().contains("固定 value"), "{error}");

        let method_structure = format!(
            "{STRUCTURE_POINTS}\n[[methods]]\nid = \"SetPid\"\ndisplay_name = \"SetPid\"\nparent = \"Process\"\nrole = \"operator\"\ntarget = \"Pid\"\ninput_args = [{{ name = \"Value\", type = \"structure\", struct_type = \"PidParam\" }}]\noutput_args = [{{ name = \"Current\", type = \"structure\", struct_type = \"PidParam\" }}]\n"
        );
        validate_points(&parse(&method_structure)).expect("结构体输入/输出方法应通过校验");
    }

    fn event_points(event_extra: &str) -> String {
        format!(
            r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[events]]
id = "TemperatureHigh"
display_name = "Temperature High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 600
{event_extra}
"#
        )
    }

    #[test]
    fn events_accept_numeric_threshold_rules() {
        validate_points(&parse(&event_points("message = \"Temperature high\"")))
            .expect("数值点位阈值事件应通过校验");
    }

    #[test]
    fn events_reject_duplicate_ids() {
        let toml = event_points(
            r#"
[[events]]
id = "TemperatureHigh"
display_name = "Duplicate"
source = "Process"
point = "Temperature"
condition = "below"
threshold = 10.0
severity = 500
"#,
        );
        let error = validate_points(&parse(&toml)).expect_err("重复事件 ID 应报错");
        assert!(error.to_string().contains("事件 ID 重复"));
    }

    #[test]
    fn events_reject_missing_source_and_bad_severity() {
        let missing_source =
            event_points("").replace("source = \"Process\"", "source = \"Missing\"");
        let error = validate_points(&parse(&missing_source)).expect_err("不存在的事件源应报错");
        assert!(error.to_string().contains("事件源对象不存在"));

        let bad_severity = event_points("").replace("severity = 600", "severity = 0");
        let error = validate_points(&parse(&bad_severity)).expect_err("severity 越界应报错");
        assert!(error.to_string().contains("severity"));
    }

    fn custom_event_points(fields: &str) -> String {
        event_points("")
            .replace(
                "[[events]]",
                r#"[[event_types]]
id = "Process.HighTemperature"
display_name = "High Temperature"
fields = [
  { name = "CurrentValue", data_type = "double" },
  { name = "Point", data_type = "string" },
]

[[events]]"#,
            )
            .replace(
                "severity = 600",
                &format!("severity = 600\nevent_type = \"Process.HighTemperature\"\n{fields}"),
            )
    }

    #[test]
    fn custom_event_type_fields_are_validated() {
        validate_points(&parse(&custom_event_points(
            r#"fields = { CurrentValue = "{value}", Point = "{point}" }"#,
        )))
        .expect("合法自定义事件字段应通过校验");

        let unknown = validate_points(&parse(&custom_event_points(r#"fields = { Missing = 1 }"#)))
            .expect_err("未声明字段应报错");
        assert!(unknown.to_string().contains("未在 event_type"), "{unknown}");

        let bad_type = validate_points(&parse(&custom_event_points(
            r#"fields = { CurrentValue = "{point}" }"#,
        )))
        .expect_err("模板展开后类型不匹配应报错");
        assert!(bad_type.to_string().contains("取值无效"), "{bad_type}");

        let missing_type = validate_points(&parse(&event_points(r#"event_type = "Missing""#)))
            .expect_err("不存在的 event_type 应报错");
        assert!(
            missing_type.to_string().contains("不存在的 event_type"),
            "{missing_type}"
        );

        let fields_without_type =
            validate_points(&parse(&event_points("fields = { CurrentValue = 1 }")))
                .expect_err("未配置 event_type 时 fields 应报错");
        assert!(
            fields_without_type.to_string().contains("不能配置 fields"),
            "{fields_without_type}"
        );
    }

    #[test]
    fn custom_event_type_inherits_fields_from_configured_parent() {
        let parent = r#"[[event_types]]
id = "Process.BaseAlarm"
display_name = "Base Alarm"
fields = [
  { name = "CurrentValue", data_type = "double" },
  { name = "Point", data_type = "string" },
]
"#;
        // 子类型排在父类型之前，且自身不声明字段，全部依赖继承。
        let child = r#"[[event_types]]
id = "Process.HighTemperature"
super_type = "Process.BaseAlarm"
display_name = "High Temperature"
fields = []
"#;
        let inherited = event_points("")
            .replace("[[events]]", &format!("{child}\n{parent}\n[[events]]"))
            .replace(
                "severity = 600",
                r#"severity = 600
event_type = "Process.HighTemperature"
fields = { CurrentValue = "{value}", Point = "{point}" }"#,
            );
        validate_points(&parse(&inherited)).expect("继承父类型字段应通过校验");

        let inherited_node_id = inherited.replace(
            "super_type = \"Process.BaseAlarm\"",
            "super_type = \"ns=2;s=Process.BaseAlarm\"",
        );
        validate_points(&parse(&inherited_node_id))
            .expect("字符串 NodeId super_type 映射配置内父 EventType 并继承字段应通过校验");

        let duplicate = event_points("").replace(
            "[[events]]",
            r#"[[event_types]]
id = "Process.BaseAlarm"
display_name = "Base Alarm"
fields = [{ name = "CurrentValue", data_type = "double" }]

[[event_types]]
id = "Process.HighTemperature"
super_type = "Process.BaseAlarm"
display_name = "High Temperature"
fields = [{ name = "CurrentValue", data_type = "double" }]

[[events]]"#,
        );
        let error = validate_points(&parse(&duplicate)).expect_err("继承链字段重名应报错");
        assert!(error.to_string().contains("含继承字段"), "{error}");

        let duplicate_node_id = duplicate.replace(
            "id = \"Process.HighTemperature\"\nsuper_type = \"Process.BaseAlarm\"",
            "id = \"Process.HighTemperature\"\nsuper_type = \"ns=2;s=Process.BaseAlarm\"",
        );
        let error = validate_points(&parse(&duplicate_node_id))
            .expect_err("字符串 NodeId 继承链字段重名应报错");
        assert!(error.to_string().contains("含继承字段"), "{error}");

        let unknown = event_points("").replace(
            "[[events]]",
            r#"[[event_types]]
id = "Process.HighTemperature"
super_type = "Process.Missing"
display_name = "High Temperature"
fields = [{ name = "CurrentValue", data_type = "double" }]

[[events]]"#,
        );
        let error = validate_points(&parse(&unknown)).expect_err("未知父类型应报错");
        assert!(error.to_string().contains("super_type"), "{error}");

        let self_ref = event_points("").replace(
            "[[events]]",
            r#"[[event_types]]
id = "Process.HighTemperature"
super_type = "Process.HighTemperature"
display_name = "High Temperature"
fields = [{ name = "CurrentValue", data_type = "double" }]

[[events]]"#,
        );
        let error = validate_points(&parse(&self_ref)).expect_err("自引用应报错");
        assert!(error.to_string().contains("不能指向自身"), "{error}");

        let self_ref_node_id = event_points("").replace(
            "[[events]]",
            r#"[[event_types]]
id = "Process.HighTemperature"
super_type = "ns=2;s=Process.HighTemperature"
display_name = "High Temperature"
fields = [{ name = "CurrentValue", data_type = "double" }]

[[events]]"#,
        );
        let error =
            validate_points(&parse(&self_ref_node_id)).expect_err("字符串 NodeId 自引用应报错");
        assert!(error.to_string().contains("不能指向自身"), "{error}");

        let cycle = event_points("").replace(
            "[[events]]",
            r#"[[event_types]]
id = "Process.AlarmA"
super_type = "Process.AlarmB"
display_name = "A"
fields = [{ name = "AValue", data_type = "double" }]

[[event_types]]
id = "Process.AlarmB"
super_type = "Process.AlarmA"
display_name = "B"
fields = [{ name = "BValue", data_type = "double" }]

[[events]]"#,
        );
        let error = validate_points(&parse(&cycle)).expect_err("循环继承应报错");
        assert!(error.to_string().contains("循环依赖"), "{error}");

        let cycle_node_id = cycle
            .replace(
                "id = \"Process.AlarmA\"\nsuper_type = \"Process.AlarmB\"",
                "id = \"Process.AlarmA\"\nsuper_type = \"ns=2;s=Process.AlarmB\"",
            )
            .replace(
                "id = \"Process.AlarmB\"\nsuper_type = \"Process.AlarmA\"",
                "id = \"Process.AlarmB\"\nsuper_type = \"ns=2;s=Process.AlarmA\"",
            );
        let error =
            validate_points(&parse(&cycle_node_id)).expect_err("字符串 NodeId 循环继承应报错");
        assert!(error.to_string().contains("循环依赖"), "{error}");
    }

    #[test]
    fn event_types_reject_duplicate_ids_and_empty_fields() {
        let duplicate = event_points("").replace(
            "[[events]]",
            r#"[[event_types]]
id = "Temperature"
display_name = "Clash"
fields = [{ name = "F", data_type = "double" }]

[[events]]"#,
        );
        let error = validate_points(&parse(&duplicate)).expect_err("事件类型 ID 与点位冲突应报错");
        assert!(error.to_string().contains("节点 ID 重复"), "{error}");

        let empty = event_points("").replace(
            "[[events]]",
            r#"[[event_types]]
id = "Process.HighTemperature"
display_name = "High"
fields = []

[[events]]"#,
        );
        let error = validate_points(&parse(&empty)).expect_err("空字段表应报错");
        assert!(error.to_string().contains("fields 不能为空"), "{error}");
    }

    #[test]
    fn events_reject_non_numeric_point() {
        let toml = event_points("")
            .replace("data_type = \"double\"", "data_type = \"string\"")
            .replace("initial_value = 25.0", "initial_value = \"ok\"");
        let error = validate_points(&parse(&toml)).expect_err("字符串点位不能作为阈值事件源");
        assert!(error.to_string().contains("标量数值类型"));
    }

    fn namespace_points(objects: &str, points: &str, views: &str) -> PointsConfig {
        parse(&format!("{objects}\n{points}\n{views}"))
    }

    #[test]
    fn endpoint_validation_rejects_cross_namespace_parent() {
        let points = namespace_points(
            r#"[[objects]]
id = "A"
namespace = "urn:a"
browse_name = "A"
display_name = "A"

[[objects]]
id = "B"
namespace = "urn:b"
parent = "A"
browse_name = "B"
display_name = "B"
"#,
            "",
            "",
        );

        let error = validate_namespaces_for_endpoint(
            &points,
            &["urn:a".into(), "urn:b".into()],
            "server-a",
        )
        .expect_err("跨 ns 父子应失败");
        let text = error.to_string();
        assert!(text.contains("server-a") && text.contains('B') && text.contains("urn:b"));
        assert!(text.contains('A') && text.contains("urn:a"));
    }

    #[test]
    fn endpoint_validation_warns_for_unexposed_namespace() {
        let points = namespace_points(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"
"#,
            r#"[[points]]
id = "Outside"
namespace = "urn:missing"
parent = "Process"
browse_name = "Outside"
display_name = "Outside"
data_type = "double"
access = "read_only"
"#,
            "",
        );

        let warnings =
            validate_namespaces_for_endpoint(&points, &["urn:primary".into()], "server-a")
                .expect("未暴露的节点只应 warning");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("Outside") && warning.contains("urn:missing")),
            "{warnings:?}"
        );
    }

    #[test]
    fn dtsp_mapping_rejects_empty_duplicate_and_writable_telemetry() {
        let base = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "A"
parent = "Process"
browse_name = "A"
display_name = "A"
data_type = "double"
initial_value = 1.0
access = "read_only"

[points.dtsp]
id = "{id}"
"#;
        validate_points(&parse(&base.replace("{id}", "line.a"))).expect("合法 DTSP 映射应通过");

        let empty =
            validate_points(&parse(&base.replace("{id}", "  "))).expect_err("空白 ID 应失败");
        assert!(empty.to_string().contains("dtsp.id 不能为空"), "{empty}");

        let duplicate = format!(
            "{}\n{}",
            base.replace("{id}", "line.a"),
            r#"[[points]]
id = "B"
parent = "Process"
browse_name = "B"
display_name = "B"
data_type = "double"
initial_value = 2.0
access = "read_only"

[points.dtsp]
id = "line.a"
"#
        );
        let error = validate_points(&parse(&duplicate)).expect_err("重复 DTSP ID 应失败");
        assert!(error.to_string().contains("DTSP 点位 ID 重复"), "{error}");

        let writable_telemetry = base
            .replace("access = \"read_only\"", "access = \"read_write\"")
            .replace("{id}", "line.a");
        let error = validate_points(&parse(&writable_telemetry))
            .expect_err("dtsp 映射的 telemetry 不允许 read_write");
        assert!(error.to_string().contains("必须为 read_only"), "{error}");
    }

    #[test]
    fn dtsp_mapping_survives_struct_field_expansion() {
        let points = parse(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Motor"
parent = "Process"
browse_name = "Motor"
display_name = "Motor"
data_type = "struct"
access = "read_only"

[[points.struct.fields]]
id = "Speed"
display_name = "Speed"
point_kind = "setpoint"
data_type = "double"
initial_value = 1.0
access = "read_write"

[points.struct.fields.dtsp]
id = "line.motor.speed"
"#,
        )
        .expand_structs()
        .expect("结构体展开应成功");
        validate_points(&points).expect("展开后的 DTSP 字段映射应通过");
        let speed = points
            .points
            .iter()
            .find(|point| point.id == "Motor.Speed")
            .expect("应展开出 Motor.Speed");
        assert_eq!(
            speed.dtsp.as_ref().map(|mapping| mapping.id.as_str()),
            Some("line.motor.speed")
        );
    }

    #[test]
    fn endpoint_validation_rejects_cross_namespace_view_reference() {
        let points = namespace_points(
            r#"[[objects]]
id = "A"
namespace = "urn:a"
browse_name = "A"
display_name = "A"

[[points]]
id = "Pa"
namespace = "urn:a"
parent = "A"
browse_name = "Pa"
display_name = "Pa"
data_type = "double"
access = "read_only"

[[objects]]
id = "B"
namespace = "urn:b"
browse_name = "B"
display_name = "B"
"#,
            "",
            r#"[[views]]
id = "Cross"
namespace = "urn:a"
display_name = "Cross"
nodes = ["Pa", "B"]
"#,
        );

        let error = validate_namespaces_for_endpoint(
            &points,
            &["urn:a".into(), "urn:b".into()],
            "server-a",
        )
        .expect_err("View 跨 ns 引用应失败");
        assert!(error.to_string().contains("Cross") && error.to_string().contains('B'));

        let same_ns = points.views[0].nodes[..1].to_vec();
        let mut valid = points.clone();
        valid.views[0].nodes = same_ns;
        validate_namespaces_for_endpoint(&valid, &["urn:a".into()], "server-a")
            .expect("同 ns View 应通过");
    }
}
