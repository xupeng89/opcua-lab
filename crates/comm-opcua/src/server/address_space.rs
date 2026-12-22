//! 地址空间注册：命名空间、诊断节点、对象层级与点位变量（含回调搬入）。
//!
//! 这是整个 server 目录里唯一与 `'static` 约束直接相关的区域：`PointDataSource`
//! 与 `Authorization` 被 `ServerBuilder` 收走并长期持有，因此它们必须以 `Arc`
//! 或“随 Server 存活的对象”形式创建，不能借用外部的临时值。

use crate::authorization::Authorization;
use crate::data_source::{
    FreshnessTableSlot, PointDataSource, WriteStats, build_freshness_table, policy_for_point,
    refresh_freshness_table,
};
use crate::security::SecuritySettings;
use anyhow::{Context, Result};
use comm_config::OpcuaConfig;
use comm_core::{FreshnessPolicy, PointStore, PointValue};
use comm_points::{
    EnumConfig, EventFieldType, EventTypeConfig, ObjectConfig, ObjectTypeConfig, PointAccess,
    PointConfig, PointDataType, PointsConfig, StructTypeConfig, VariableTypeConfig, ViewConfig,
};
use open62541::{
    Attributes, CustomDataType, DataTypeNode, Node, ObjectNode, Server, ServerRunner, VariableNode,
    ua,
};
use open62541_sys::{
    UA_NS0ID_AGGREGATES, UA_NS0ID_ANALOGITEMTYPE, UA_NS0ID_BASEDATATYPE,
    UA_NS0ID_BASEDATAVARIABLETYPE, UA_NS0ID_BASEEVENTTYPE, UA_NS0ID_BASEOBJECTTYPE,
    UA_NS0ID_BOOLEAN, UA_NS0ID_DATATYPEENCODINGTYPE, UA_NS0ID_DOUBLE, UA_NS0ID_ENUMERATION,
    UA_NS0ID_ENUMVALUETYPE, UA_NS0ID_EUINFORMATION, UA_NS0ID_HASCOMPONENT, UA_NS0ID_HASENCODING,
    UA_NS0ID_HASMODELLINGRULE, UA_NS0ID_HASPROPERTY, UA_NS0ID_HASSUBTYPE,
    UA_NS0ID_HASTYPEDEFINITION, UA_NS0ID_INT32, UA_NS0ID_INT64, UA_NS0ID_LOCALIZEDTEXT,
    UA_NS0ID_MODELLINGRULE_MANDATORY, UA_NS0ID_OBJECTSFOLDER, UA_NS0ID_ORGANIZES,
    UA_NS0ID_PROPERTYTYPE, UA_NS0ID_RANGE, UA_NS0ID_REFERENCES, UA_NS0ID_STRING,
    UA_NS0ID_STRUCTURE, UA_NS0ID_UINT32, UA_NS0ID_UINT64, UA_NS0ID_VIEWSFOLDER,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use super::builder::build_server;
use super::diagnostics::{DiagnosticsNodes, add_diagnostic_node, write_u64};
use super::history::{self, HistorySlot, current_store};
use super::values::{member_structure_default, migrate_structure_value, point_ua_data_type};
use crate::data_source::StructureSpec;

/// 配置内枚举的注册索引：id -> (namespace 索引, DataType 节点, 自定义 UA_DataType)。
type EnumNodeIndex = HashMap<String, (u16, ua::NodeId, CustomDataType)>;

/// 点位解析出的 DataType 节点、自定义枚举类型与结构编码规格。
type ResolvedPointDataType = (ua::NodeId, Option<CustomDataType>, Option<StructureSpec>);

/// 类型成员解析上下文：枚举 DataType 索引与枚举配置（解析 initial_value 变体名）。
struct TypeMemberResolver<'a> {
    enum_nodes: &'a EnumNodeIndex,
    enum_configs: &'a HashMap<String, EnumConfig>,
    struct_types: &'a HashMap<String, (u16, ua::NodeId, StructureSpec)>,
    struct_configs: &'a HashMap<String, StructTypeConfig>,
}

impl TypeMemberResolver<'_> {
    /// 成员变量的 UA DataType：内置类型直接映射，枚举/结构按配置引用查已注册节点。
    fn data_type(&self, ns: u16, member: &comm_points::TypeMemberConfig) -> Result<ua::NodeId> {
        match member.data_type {
            PointDataType::Enum => {
                let enum_type = member.enum_type.as_deref().with_context(|| {
                    format!(
                        "类型成员 {} 设置 data_type = enum 但缺少 enum_type",
                        member.browse_name
                    )
                })?;
                let Some((enum_ns, node_id, _)) = self.enum_nodes.get(enum_type) else {
                    anyhow::bail!(
                        "类型成员 {} 引用的枚举类型 {enum_type} 未在当前端点注册",
                        member.browse_name
                    );
                };
                anyhow::ensure!(
                    *enum_ns == ns,
                    "类型成员 {} 与其枚举类型 {enum_type} 的 namespace 不一致",
                    member.browse_name
                );
                Ok(node_id.clone())
            }
            PointDataType::Structure => {
                let struct_type = member.struct_type.as_deref().with_context(|| {
                    format!(
                        "类型成员 {} 设置 data_type = structure 但缺少 struct_type",
                        member.browse_name
                    )
                })?;
                let Some((struct_ns, node_id, _)) = self.struct_types.get(struct_type) else {
                    anyhow::bail!(
                        "类型成员 {} 引用的结构类型 {struct_type} 未在当前端点注册",
                        member.browse_name
                    );
                };
                anyhow::ensure!(
                    *struct_ns == ns,
                    "类型成员 {} 与其结构类型 {struct_type} 的 namespace 不一致",
                    member.browse_name
                );
                Ok(node_id.clone())
            }
            _ => Ok(point_ua_data_type(member.data_type)),
        }
    }

    /// VariableType 自身的 DataType：内置类型直接映射，枚举/结构类型查已注册节点。
    fn variable_type_data_type(
        &self,
        ns: u16,
        variable_type: &VariableTypeConfig,
    ) -> Result<ua::NodeId> {
        match variable_type.data_type {
            None => Ok(ua::NodeId::ns0(UA_NS0ID_BASEDATATYPE)),
            Some(PointDataType::Enum) => {
                let enum_type = variable_type.enum_type.as_deref().with_context(|| {
                    format!(
                        "VariableType {} 设置 data_type = enum 但缺少 enum_type",
                        variable_type.id
                    )
                })?;
                let Some((enum_ns, node_id, _)) = self.enum_nodes.get(enum_type) else {
                    anyhow::bail!(
                        "VariableType {} 引用的枚举类型 {enum_type} 未在当前端点注册",
                        variable_type.id
                    );
                };
                anyhow::ensure!(
                    *enum_ns == ns,
                    "VariableType {} 与其枚举类型 {enum_type} 的 namespace 不一致",
                    variable_type.id
                );
                Ok(node_id.clone())
            }
            Some(PointDataType::Structure) => {
                let struct_type = variable_type.struct_type.as_deref().with_context(|| {
                    format!(
                        "VariableType {} 设置 data_type = structure 但缺少 struct_type",
                        variable_type.id
                    )
                })?;
                let Some((struct_ns, node_id, _)) = self.struct_types.get(struct_type) else {
                    anyhow::bail!(
                        "VariableType {} 引用的结构类型 {struct_type} 未在当前端点注册",
                        variable_type.id
                    );
                };
                anyhow::ensure!(
                    *struct_ns == ns,
                    "VariableType {} 与其结构类型 {struct_type} 的 namespace 不一致",
                    variable_type.id
                );
                Ok(node_id.clone())
            }
            Some(PointDataType::Struct) => anyhow::bail!(
                "VariableType {} 的 data_type 不支持 struct（请使用 structure）",
                variable_type.id
            ),
            Some(data_type) => Ok(point_ua_data_type(data_type)),
        }
    }

    /// 成员可选 initial_value 对应的 UA Variant；枚举/结构按自定义类型编码。
    fn initial_variant(
        &self,
        member: &comm_points::TypeMemberConfig,
    ) -> Result<Option<ua::Variant>> {
        let Some(value) =
            super::values::member_initial_value(member, self.enum_configs, self.struct_configs)?
        else {
            return Ok(None);
        };
        match member.data_type {
            PointDataType::Enum => {
                let enum_type = member.enum_type.as_deref().with_context(|| {
                    format!(
                        "类型成员 {} 设置 data_type = enum 但缺少 enum_type",
                        member.browse_name
                    )
                })?;
                let raw = match value {
                    PointValue::Int32(value) => value,
                    _ => anyhow::bail!("枚举成员 {} 初始值类型异常", member.browse_name),
                };
                let Some((_, _, custom_type)) = self.enum_nodes.get(enum_type) else {
                    anyhow::bail!(
                        "类型成员 {} 引用的枚举类型 {enum_type} 未在当前端点注册",
                        member.browse_name
                    );
                };
                return Ok(Some(custom_type.int32_variant(raw)));
            }
            PointDataType::Structure => {
                let struct_type = member.struct_type.as_deref().with_context(|| {
                    format!(
                        "类型成员 {} 设置 data_type = structure 但缺少 struct_type",
                        member.browse_name
                    )
                })?;
                let Some((_, _, spec)) = self.struct_types.get(struct_type) else {
                    anyhow::bail!(
                        "类型成员 {} 引用的结构类型 {struct_type} 未在当前端点注册",
                        member.browse_name
                    );
                };
                let PointValue::Structure(structure) = value else {
                    anyhow::bail!("结构成员 {} 初始值类型异常", member.browse_name);
                };
                let scalars = spec.scalars_from_value(&structure).with_context(|| {
                    format!("结构成员 {} 初始值与结构定义不匹配", member.browse_name)
                })?;
                let variant = spec
                    .data_type
                    .structure_variant(&spec.kinds, &scalars)
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "结构成员 {} 的初始值无法编码为结构 Variant",
                            member.browse_name
                        )
                    })?;
                return Ok(Some(variant));
            }
            _ => {}
        }
        let variant = crate::data_source::point_value_variant(&value).with_context(|| {
            format!(
                "类型成员 {} 初始值无法转换为 UA Variant",
                member.browse_name
            )
        })?;
        Ok(Some(variant))
    }
}

/// 解析结构字段的标量类型与 UA DataType 节点：枚举字段指向配置内枚举节点。
fn struct_field_ua_type(
    ns: u16,
    struct_type_id: &str,
    field: &comm_points::StructTypeFieldConfig,
    enum_nodes: &EnumNodeIndex,
) -> Result<(open62541::StructureScalarKind, ua::NodeId)> {
    let kind = StructureSpec::kind_for(field.data_type).with_context(|| {
        format!(
            "结构类型 {struct_type_id} 字段 {} 的类型不受支持",
            field.name
        )
    })?;
    if field.data_type != PointDataType::Enum {
        return Ok((kind, point_ua_data_type(field.data_type)));
    }
    let enum_type = field.enum_type.as_deref().with_context(|| {
        format!(
            "结构类型 {struct_type_id} 字段 {} 设置 data_type = enum 但缺少 enum_type",
            field.name
        )
    })?;
    let Some((enum_ns, node_id, _)) = enum_nodes.get(enum_type) else {
        anyhow::bail!(
            "结构类型 {struct_type_id} 字段 {} 引用的枚举类型 {enum_type} 未在当前端点注册",
            field.name
        );
    };
    anyhow::ensure!(
        *enum_ns == ns,
        "结构类型 {struct_type_id} 字段 {} 与其枚举类型 {enum_type} 的 namespace 不一致",
        field.name
    );
    Ok((kind, node_id.clone()))
}

fn layout_member_resolver(layout: &NodeLayout) -> TypeMemberResolver<'_> {
    TypeMemberResolver {
        enum_nodes: &layout.enum_nodes,
        enum_configs: &layout.enum_configs,
        struct_types: &layout.struct_types,
        struct_configs: &layout.struct_configs,
    }
}

/// 单个已配置完成、等待启动的 Server 实例。
pub(crate) struct ServerRuntime {
    pub(crate) server: Server,
    pub(crate) runner: ServerRunner,
    pub(crate) diagnostics: DiagnosticsNodes,
    /// 访问控制回调在 Server 运行期间必须保持有效，不能提前释放。
    pub(crate) authorization: Option<Arc<Authorization>>,
    /// 事件规则引用到的对象 ID → 本 Server 命名空间下的 NodeId。
    pub(crate) event_sources: HashMap<String, ua::NodeId>,
    /// 已暴露的自定义事件类型 ID → EventType 节点 NodeId。
    pub(crate) event_types: HashMap<String, ua::NodeId>,
    /// 历史缓冲由所有 Server 实例共享；同时用于保持原生回调上下文存活。
    pub(crate) _history: HistorySlot,
    /// 地址空间布局索引（命名空间、对象与类型节点映射），增量热更新复用。
    pub(crate) layout: NodeLayout,
}

/// 地址空间布局索引：初次构建与增量热更新共用，保证两条路注册的节点形态一致。
#[derive(Clone)]
pub(crate) struct NodeLayout {
    pub(crate) primary: String,
    pub(crate) namespace_uris: Vec<String>,
    pub(crate) ns_list: Vec<u16>,
    pub(crate) objects: HashMap<String, (u16, ua::NodeId)>,
    pub(crate) skipped_objects: HashSet<String>,
    pub(crate) enum_nodes: HashMap<String, (u16, ua::NodeId, CustomDataType)>,
    pub(crate) enum_configs: HashMap<String, EnumConfig>,
    pub(crate) struct_types: HashMap<String, (u16, ua::NodeId, StructureSpec)>,
    pub(crate) struct_configs: HashMap<String, StructTypeConfig>,
    pub(crate) variable_types: HashMap<String, (u16, ua::NodeId)>,
    pub(crate) object_types: HashMap<String, (u16, ua::NodeId)>,
    pub(crate) event_types: HashMap<String, (u16, ua::NodeId)>,
    /// 本连接全局 `reliability.stale_after_ms` 解析出的策略，热更新重算逐点策略时复用。
    pub(crate) global_freshness: FreshnessPolicy,
    /// 与所有点位数据源共享的逐点陈旧策略槽。
    pub(crate) freshness: FreshnessTableSlot,
}

impl NodeLayout {
    /// 用新的点位配置刷新共享策略槽；不重建节点、不重置已有点位的接收时间。
    pub(crate) fn refresh_freshness(&self, points: &PointsConfig) {
        refresh_freshness_table(&self.freshness, points, self.global_freshness);
    }
}
/// 给业务节点挂一个只读字符串 Property 子节点（`HasProperty`）。
///
/// NodeId 约定 `<owner-id>.__meta.<属性名>`，客户端可用固定全局 NodeId 读取，
/// 也可以通过 Browse（引用类型 HasProperty）发现。
fn add_text_property(
    server: &Server,
    ns: u16,
    parent_node_id: &ua::NodeId,
    owner_id: &str,
    name: &str,
    value: &str,
) -> Result<()> {
    let meta_id = format!("{owner_id}.__meta.{name}");
    let node_id = ua::NodeId::string(ns, &meta_id);
    let display_name = ua::LocalizedText::new("zh-CN", name)?;
    let attributes = ua::VariableAttributes::default()
        .with_data_type(&ua::NodeId::ns0(UA_NS0ID_STRING))
        .with_value_rank(-1)
        .with_access_level(&ua::AccessLevelType::NONE.with_current_read(true))
        .with_display_name(&display_name);

    server
        .add_variable_node(VariableNode {
            requested_new_node_id: Some(node_id.clone()),
            parent_node_id: parent_node_id.clone(),
            reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASPROPERTY),
            browse_name: ua::QualifiedName::new(ns, name),
            type_definition: ua::NodeId::ns0(UA_NS0ID_PROPERTYTYPE),
            attributes,
        })
        .with_context(|| format!("注册元数据属性失败: {owner_id}.{name}"))?;

    server
        .write_value(&node_id, &ua::Variant::scalar(ua::String::new(value)?))
        .with_context(|| format!("写入元数据属性失败: {owner_id}.{name}"))?;

    Ok(())
}

/// 给点位挂标准 `EngineeringUnits` Property（值为 EUInformation 结构）。
///
/// 旧实现把单位写成纯字符串；改成 EUInformation 后 UaExpert / 第三方客户端
/// 能读到单位码（UNECE）、单位名称与描述。NodeId 仍为
/// `<owner-id>.__meta.EngineeringUnits`，BrowseName 与引用关系不变。
fn add_eu_information_property(
    server: &Server,
    ns: u16,
    parent_node_id: &ua::NodeId,
    owner_id: &str,
    unit: &str,
    unit_id: i32,
) -> Result<()> {
    add_eu_property_node(server, ns, parent_node_id, owner_id, unit, unit_id).map(|_| ())
}

/// 同 [`add_eu_information_property`]，返回属性节点 NodeId（供类型成员添加建模规则）。
fn add_eu_property_node(
    server: &Server,
    ns: u16,
    parent_node_id: &ua::NodeId,
    owner_id: &str,
    unit: &str,
    unit_id: i32,
) -> Result<ua::NodeId> {
    let meta_id = format!("{owner_id}.__meta.{}", crate::PROPERTY_ENGINEERING_UNITS);
    let node_id = ua::NodeId::string(ns, &meta_id);
    let display_name = ua::LocalizedText::new("zh-CN", crate::PROPERTY_ENGINEERING_UNITS)?;
    let attributes = ua::VariableAttributes::default()
        .with_data_type(&ua::NodeId::ns0(UA_NS0ID_EUINFORMATION))
        .with_value_rank(-1)
        .with_access_level(&ua::AccessLevelType::NONE.with_current_read(true))
        .with_display_name(&display_name);

    server
        .add_variable_node(VariableNode {
            requested_new_node_id: Some(node_id.clone()),
            parent_node_id: parent_node_id.clone(),
            reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASPROPERTY),
            browse_name: ua::QualifiedName::new(ns, crate::PROPERTY_ENGINEERING_UNITS),
            type_definition: ua::NodeId::ns0(UA_NS0ID_PROPERTYTYPE),
            attributes,
        })
        .with_context(|| format!("注册 EngineeringUnits 失败: {owner_id}"))?;

    // unitId = 0 表示未指定单位码，此时 namespaceUri 留空（按规范约定）。
    let namespace_uri = if unit_id > 0 {
        crate::ENGINEERING_UNIT_NAMESPACE_URI
    } else {
        ""
    };
    let value = ua::EUInformation::new(namespace_uri, unit_id, unit, unit)
        .with_context(|| format!("构造 EngineeringUnits 失败: {owner_id}"))?;
    server
        .write_value(&node_id, &ua::Variant::scalar(value))
        .with_context(|| format!("写入 EngineeringUnits 失败: {owner_id}"))?;

    Ok(node_id)
}

/// 给模拟量点位挂标准 `EURange` Property（`AnalogItemType` 的必选组件）。
///
/// 值是 UA `Range` 结构（`low` / `high`），线路上按 `ExtensionObject` 编码；客户端读出来
/// 即可拿到量程。NodeId 仍沿用 `<owner-id>.__meta.EURange` 约定。
fn add_range_property(
    server: &Server,
    ns: u16,
    parent_node_id: &ua::NodeId,
    owner_id: &str,
    limits: &comm_points::LimitsConfig,
) -> Result<()> {
    let meta_id = format!("{owner_id}.__meta.{}", crate::PROPERTY_EURANGE);
    let node_id = ua::NodeId::string(ns, &meta_id);
    let display_name = ua::LocalizedText::new("zh-CN", crate::PROPERTY_EURANGE)?;
    let attributes = ua::VariableAttributes::default()
        .with_data_type(&ua::NodeId::ns0(UA_NS0ID_RANGE))
        .with_value_rank(-1)
        .with_access_level(&ua::AccessLevelType::NONE.with_current_read(true))
        .with_display_name(&display_name);

    server
        .add_variable_node(VariableNode {
            requested_new_node_id: Some(node_id.clone()),
            parent_node_id: parent_node_id.clone(),
            reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASPROPERTY),
            browse_name: ua::QualifiedName::new(ns, crate::PROPERTY_EURANGE),
            type_definition: ua::NodeId::ns0(UA_NS0ID_PROPERTYTYPE),
            attributes,
        })
        .with_context(|| format!("注册 EURange 失败: {owner_id}"))?;

    server
        .write_value(
            &node_id,
            &ua::Variant::scalar(ua::Range::new(limits.min, limits.max)),
        )
        .with_context(|| format!("写入 EURange 失败: {owner_id}"))?;

    Ok(())
}

/// 给枚举 DataType 节点挂标准 `EnumValues` 属性（EnumValueType[]，值显式给出）。
///
/// 支持任意 int32 取值（稀疏值、位/状态码）；BrowseName 取 ns0 的 `EnumValues`。
fn add_enum_values_property(
    server: &Server,
    ns: u16,
    type_node_id: &ua::NodeId,
    enum_id: &str,
    ordered: &[&comm_points::EnumVariantConfig],
) -> Result<()> {
    let values_id = format!("{enum_id}.EnumValues");
    let node_id = ua::NodeId::string(ns, &values_id);
    let display_name = ua::LocalizedText::new("zh-CN", "EnumValues")?;
    let attributes = ua::VariableAttributes::default()
        .with_data_type(&ua::NodeId::ns0(UA_NS0ID_ENUMVALUETYPE))
        .with_value_rank(1)
        .with_array_dimensions(&[0])
        .with_access_level(&ua::AccessLevelType::NONE.with_current_read(true))
        .with_display_name(&display_name);

    server
        .add_variable_node(VariableNode {
            requested_new_node_id: Some(node_id.clone()),
            parent_node_id: type_node_id.clone(),
            reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASPROPERTY),
            browse_name: ua::QualifiedName::new(0, "EnumValues"),
            type_definition: ua::NodeId::ns0(UA_NS0ID_PROPERTYTYPE),
            attributes,
        })
        .with_context(|| format!("注册枚举 {enum_id} 的 EnumValues 失败"))?;

    let mut entries = Vec::with_capacity(ordered.len());
    for variant in ordered {
        let label = variant.display_name.as_deref().unwrap_or(&variant.name);
        entries.push(
            ua::EnumValueType::new(variant.value, label, label)
                .with_context(|| format!("构造枚举 {enum_id} 的 EnumValues 失败"))?,
        );
    }
    server
        .write_value(
            &node_id,
            &ua::Variant::array(ua::Array::from_slice(&entries)),
        )
        .with_context(|| format!("写入枚举 {enum_id} 的 EnumValues 失败"))?;
    Ok(())
}

/// 给枚举 DataType 节点挂标准 `EnumStrings` 属性（按值排序的 LocalizedText[]）。
///
/// 只有取值恰为 `0..n-1` 时才能用下标表达，因此调用方只在连续取值时写该属性；
/// 稀疏取值由 `EnumValues` 与 `EnumDefinition` 表达。
fn add_enum_strings_property(
    server: &Server,
    ns: u16,
    type_node_id: &ua::NodeId,
    enum_id: &str,
    ordered: &[&comm_points::EnumVariantConfig],
) -> Result<()> {
    let strings_id = format!("{enum_id}.EnumStrings");
    let node_id = ua::NodeId::string(ns, &strings_id);
    let display_name = ua::LocalizedText::new("zh-CN", "EnumStrings")?;
    let attributes = ua::VariableAttributes::default()
        .with_data_type(&ua::NodeId::ns0(UA_NS0ID_LOCALIZEDTEXT))
        .with_value_rank(1)
        .with_array_dimensions(&[0])
        .with_access_level(&ua::AccessLevelType::NONE.with_current_read(true))
        .with_display_name(&display_name);

    server
        .add_variable_node(VariableNode {
            requested_new_node_id: Some(node_id.clone()),
            parent_node_id: type_node_id.clone(),
            reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASPROPERTY),
            browse_name: ua::QualifiedName::new(0, "EnumStrings"),
            type_definition: ua::NodeId::ns0(UA_NS0ID_PROPERTYTYPE),
            attributes,
        })
        .with_context(|| format!("注册枚举 {enum_id} 的 EnumStrings 失败"))?;

    let mut ordered_texts = Vec::with_capacity(ordered.len());
    for variant in ordered {
        ordered_texts.push(
            ua::LocalizedText::new(
                "zh-CN",
                variant.display_name.as_deref().unwrap_or(&variant.name),
            )
            .with_context(|| format!("构造枚举 {enum_id} 的 EnumStrings 失败"))?,
        );
    }
    server
        .write_value(
            &node_id,
            &ua::Variant::array(ua::Array::from_slice(&ordered_texts)),
        )
        .with_context(|| format!("写入枚举 {enum_id} 的 EnumStrings 失败"))?;
    Ok(())
}

/// `EnumStrings` 按下标对应枚举值，只有取值恰为 `0..n-1` 时语义才成立。
fn enum_values_are_contiguous(ordered: &[&comm_points::EnumVariantConfig]) -> bool {
    ordered
        .iter()
        .enumerate()
        .all(|(index, variant)| variant.value == index as i32)
}

/// 在类型节点下注册一个成员变量声明（Mandatory 实例声明模板）。
///
/// 实例化该类型时，open62541 只复制带 `HasModellingRule → Mandatory` 的子节点；
/// 成员若配置了工程单位，再挂 `EngineeringUnits`（EUInformation）属性，随成员一起被复制。
fn add_type_member(
    server: &Server,
    ns: u16,
    type_node_id: &ua::NodeId,
    owner_id: &str,
    member: &comm_points::TypeMemberConfig,
    resolver: &TypeMemberResolver<'_>,
) -> Result<()> {
    let data_type = resolver.data_type(ns, member)?;
    let value_rank = member.data_type.value_rank().unwrap_or(-1);
    let access = match member.access.as_ref().unwrap_or(&PointAccess::ReadOnly) {
        PointAccess::ReadOnly => ua::AccessLevelType::NONE.with_current_read(true),
        PointAccess::ReadWrite => ua::AccessLevelType::NONE
            .with_current_read(true)
            .with_current_write(true),
    };
    let display_name = ua::LocalizedText::new("zh-CN", member.display_name())?;
    let mut attributes = ua::VariableAttributes::default()
        .with_data_type(&data_type)
        .with_value_rank(value_rank)
        .with_access_level(&access)
        .with_display_name(&display_name);
    if value_rank == 1 {
        attributes = attributes.with_array_dimensions(&[0]);
    }
    if let Some(description) = member.description.as_deref() {
        attributes = attributes.with_description(&ua::LocalizedText::new("zh-CN", description)?);
    }
    let reference_type = if member.property {
        ua::NodeId::ns0(UA_NS0ID_HASPROPERTY)
    } else {
        ua::NodeId::ns0(UA_NS0ID_HASCOMPONENT)
    };

    let member_node_id = server
        .add_variable_node(VariableNode {
            requested_new_node_id: None,
            parent_node_id: type_node_id.clone(),
            reference_type_id: reference_type,
            browse_name: ua::QualifiedName::new(ns, &member.browse_name),
            type_definition: ua::NodeId::ns0(UA_NS0ID_BASEDATAVARIABLETYPE),
            attributes,
        })
        .with_context(|| format!("注册类型 {owner_id} 的成员 {} 失败", member.browse_name))?;
    if let Some(variant) = resolver.initial_variant(member)? {
        server
            .write_value(&member_node_id, &variant)
            .with_context(|| {
                format!(
                    "写入类型 {owner_id} 成员 {} 的 initial_value 失败",
                    member.browse_name
                )
            })?;
    }

    // Mandatory 建模规则：实例化类型时复制到实例（无该引用会被视为可选而跳过）。
    server
        .add_reference(
            &member_node_id,
            &ua::NodeId::ns0(UA_NS0ID_HASMODELLINGRULE),
            &ua::ExpandedNodeId::numeric(0, UA_NS0ID_MODELLINGRULE_MANDATORY),
            true,
        )
        .with_context(|| {
            format!(
                "添加类型 {owner_id} 成员 {} 的 ModellingRule 失败",
                member.browse_name
            )
        })?;

    if let Some(unit) = member.engineering_unit.as_deref() {
        let member_owner = format!("{owner_id}.{}", member.browse_name);
        let units_node = add_eu_property_node(
            server,
            ns,
            &member_node_id,
            &member_owner,
            unit,
            member.engineering_unit_id.unwrap_or(0),
        )
        .with_context(|| {
            format!(
                "为类型 {owner_id} 成员 {} 注册 EngineeringUnits 失败",
                member.browse_name
            )
        })?;
        // 嵌套属性同样需要 Mandatory 规则，否则递归复制成员时会被跳过。
        server
            .add_reference(
                &units_node,
                &ua::NodeId::ns0(UA_NS0ID_HASMODELLINGRULE),
                &ua::ExpandedNodeId::numeric(0, UA_NS0ID_MODELLINGRULE_MANDATORY),
                true,
            )
            .with_context(|| {
                format!(
                    "为类型 {owner_id} 成员 {} 的 EngineeringUnits 添加 ModellingRule 失败",
                    member.browse_name
                )
            })?;
    }
    Ok(())
}

/// 为自定义 EventType 添加字段属性节点（HasProperty + Mandatory 建模规则）。
/// 注册单个自定义 EventType 节点及其字段属性；命名空间未在端点暴露时返回 `Ok(None)`。
fn add_event_type_registered(
    server: &Server,
    ns: u16,
    super_type: ua::NodeId,
    event_type: &EventTypeConfig,
) -> Result<()> {
    let node_id = ua::NodeId::string(ns, &event_type.id);
    let display_name = ua::LocalizedText::new("zh-CN", &event_type.display_name)?;
    let mut attributes = ua::ObjectTypeAttributes::default()
        .with_display_name(&display_name)
        .with_is_abstract(false);
    if let Some(description) = event_type.description.as_deref() {
        attributes = attributes.with_description(&ua::LocalizedText::new("zh-CN", description)?);
    }
    server
        .add_node(
            Node::new(
                super_type,
                ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                ua::QualifiedName::new(ns, event_type.browse_name()),
                attributes,
            )
            .with_requested_new_node_id(node_id.clone()),
        )
        .with_context(|| format!("注册 EventType {} 失败", event_type.id))?;
    add_event_type_fields(server, ns, &node_id, event_type)?;
    Ok(())
}

/// 解析 EventType 的父类型节点：配置内 EventType（含按标识符映射的字符串 NodeId）优先查
/// 已注册索引，否则按 NodeId 文本解析；未配置时使用标准 BaseEventType。
fn event_type_super_node(
    event_types: &HashMap<String, (u16, ua::NodeId)>,
    points: &PointsConfig,
    ns: u16,
    super_type: Option<&str>,
    owner_id: &str,
) -> Result<ua::NodeId> {
    match super_type {
        None => Ok(ua::NodeId::ns0(UA_NS0ID_BASEEVENTTYPE)),
        Some(text) => {
            if let Some(parent) = points.event_type_by_reference(text) {
                let (super_ns, node_id) = event_types.get(&parent.id).with_context(|| {
                    format!("EventType {owner_id} 的父类型 {} 未注册", parent.id)
                })?;
                anyhow::ensure!(
                    *super_ns == ns,
                    "EventType {owner_id} 与父类型 {} 的 namespace 不一致",
                    parent.id
                );
                Ok(node_id.clone())
            } else {
                text.parse::<ua::NodeId>()
                    .with_context(|| format!("EventType {owner_id} 的 super_type 无法解析: {text}"))
            }
        }
    }
}

/// 在线新增自定义 EventType 节点并登记到布局索引。
pub(crate) fn register_event_type_node(
    server: &Server,
    layout: &mut NodeLayout,
    points: &PointsConfig,
    event_type: &EventTypeConfig,
) -> Result<()> {
    let Some(ns) = resolve_node_namespace(
        event_type.namespace.as_deref(),
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    ) else {
        return Ok(());
    };
    let super_type = event_type_super_node(
        &layout.event_types,
        points,
        ns,
        event_type.super_type.as_deref(),
        &event_type.id,
    )?;
    let node_id = ua::NodeId::string(ns, &event_type.id);
    add_event_type_registered(server, ns, super_type, event_type)?;
    layout
        .event_types
        .insert(event_type.id.clone(), (ns, node_id));
    Ok(())
}

/// 按父子依赖分批在线注册新增的 EventType，避免配置顺序把子类型排在父类型之前。
pub(crate) fn register_event_types_added(
    server: &Server,
    layout: &mut NodeLayout,
    points: &PointsConfig,
    added: &[EventTypeConfig],
) -> Result<()> {
    let mut pending: Vec<&EventTypeConfig> = added.iter().collect();
    let mut skipped: HashSet<String> = HashSet::new();
    while !pending.is_empty() {
        let before = pending.len();
        let mut unresolved = Vec::new();
        for event_type in pending {
            if skipped.contains(&event_type.id) {
                continue;
            }
            if let Some(parent_id) = event_type
                .super_type
                .as_deref()
                .and_then(|super_type| points.event_type_by_reference(super_type))
                .map(|parent| parent.id.as_str())
            {
                if skipped.contains(parent_id) {
                    skipped.insert(event_type.id.clone());
                    continue;
                }
                if !layout.event_types.contains_key(parent_id) {
                    unresolved.push(event_type);
                    continue;
                }
            }
            if resolve_node_namespace(
                event_type.namespace.as_deref(),
                &layout.primary,
                &layout.namespace_uris,
                &layout.ns_list,
            )
            .is_none()
            {
                skipped.insert(event_type.id.clone());
                continue;
            }
            register_event_type_node(server, layout, points, event_type)?;
        }
        anyhow::ensure!(
            unresolved.len() < before,
            "EventType super_type 无法解析：父类型不存在或存在循环依赖"
        );
        pending = unresolved;
    }
    Ok(())
}

/// 递归删除节点及其聚合子节点，避免类型成员上的 EngineeringUnits 等属性残留为孤儿。
fn delete_node_tree(server: &Server, node_id: &ua::NodeId) -> Result<()> {
    if let Ok((references, _)) = server.browse(
        64,
        &ua::BrowseDescription::default()
            .with_node_id(node_id)
            .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_AGGREGATES))
            .with_include_subtypes(true),
    ) {
        for reference in references {
            delete_node_tree(server, reference.node_id().node_id())?;
        }
    }
    server.delete_node(node_id)?;
    Ok(())
}

/// 删除类型节点下的全部聚合子节点（HasProperty / HasComponent 成员声明）。
fn variable_type_attributes(
    ns: u16,
    variable_type: &VariableTypeConfig,
    resolver: &TypeMemberResolver<'_>,
) -> Result<ua::VariableTypeAttributes> {
    let display_name = ua::LocalizedText::new("zh-CN", &variable_type.display_name)?;
    let data_type = resolver.variable_type_data_type(ns, variable_type)?;
    let value_rank = variable_type
        .data_type
        .and_then(PointDataType::value_rank)
        .unwrap_or(-1);
    let mut attributes = ua::VariableTypeAttributes::default()
        .with_display_name(&display_name)
        .with_data_type(&data_type)
        .with_value_rank(value_rank)
        .with_is_abstract(variable_type.is_abstract);
    if value_rank == 1 {
        attributes = attributes.with_array_dimensions(&[0]);
    }
    if let Some(description) = variable_type.description.as_deref() {
        attributes = attributes.with_description(&ua::LocalizedText::new("zh-CN", description)?);
    }
    Ok(attributes)
}

fn add_variable_type_node(
    server: &Server,
    ns: u16,
    super_type: ua::NodeId,
    variable_type: &VariableTypeConfig,
    resolver: &TypeMemberResolver<'_>,
) -> Result<()> {
    let attributes = variable_type_attributes(ns, variable_type, resolver)?;
    let node_id = ua::NodeId::string(ns, &variable_type.id);
    server
        .add_node(
            Node::new(
                super_type,
                ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                ua::QualifiedName::new(ns, variable_type.browse_name()),
                attributes,
            )
            .with_requested_new_node_id(node_id.clone()),
        )
        .with_context(|| format!("注册 VariableType {} 失败", variable_type.id))?;
    for member in &variable_type.members {
        add_type_member(server, ns, &node_id, &variable_type.id, member, resolver)?;
    }
    Ok(())
}

fn delete_aggregate_children(server: &Server, type_node_id: &ua::NodeId) {
    if let Ok((references, _)) = server.browse(
        64,
        &ua::BrowseDescription::default()
            .with_node_id(type_node_id)
            .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_AGGREGATES))
            .with_include_subtypes(true),
    ) {
        for reference in references {
            let _ = delete_node_tree(server, reference.node_id().node_id());
        }
    }
}

/// 删除 HasProperty 子节点（EventType 字段）。
fn delete_has_property_children(server: &Server, type_node_id: &ua::NodeId) {
    if let Ok((references, _)) = server.browse(
        64,
        &ua::BrowseDescription::default()
            .with_node_id(type_node_id)
            .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASPROPERTY))
            .with_include_subtypes(true),
    ) {
        for reference in references {
            let child = reference.node_id().node_id().clone();
            let _ = server.delete_node(&child);
        }
    }
}

/// 重建类型节点前临时摘除 open62541 删除约束会检查的引用：
/// 向前的 HasSubtype（子类型）与反向的 HasTypeDefinition（实例）。
struct DetachedTypeRefs {
    subtypes: Vec<ua::NodeId>,
    instances: Vec<ua::NodeId>,
}

fn detach_type_node_refs(server: &Server, node_id: &ua::NodeId) -> Result<DetachedTypeRefs> {
    let mut subtypes = Vec::new();
    let (references, _) = server
        .browse(
            4096,
            &ua::BrowseDescription::default()
                .with_node_id(node_id)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE))
                .with_include_subtypes(false),
        )
        .with_context(|| format!("浏览类型节点 {node_id} 的子类型失败"))?;
    for reference in references {
        let child = reference.node_id().node_id().clone();
        if child != *node_id && !subtypes.contains(&child) {
            subtypes.push(child);
        }
    }
    for child in &subtypes {
        server
            .delete_reference(
                node_id,
                &ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                &child.clone().into(),
                true,
                true,
            )
            .with_context(|| format!("临时移除类型节点 {node_id} 的子类型引用失败"))?;
    }

    let mut instances = Vec::new();
    let (references, _) = server
        .browse(
            4096,
            &ua::BrowseDescription::default()
                .with_node_id(node_id)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION))
                .with_browse_direction(&ua::BrowseDirection::INVERSE)
                .with_include_subtypes(false),
        )
        .with_context(|| format!("浏览类型节点 {node_id} 的实例引用失败"))?;
    for reference in references {
        let instance = reference.node_id().node_id().clone();
        if !instances.contains(&instance) {
            instances.push(instance);
        }
    }
    for instance in &instances {
        server
            .delete_reference(
                instance,
                &ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION),
                &node_id.clone().into(),
                true,
                true,
            )
            .with_context(|| format!("临时移除类型节点 {node_id} 的实例引用失败"))?;
    }

    Ok(DetachedTypeRefs {
        subtypes,
        instances,
    })
}

fn restore_type_node_refs(
    server: &Server,
    node_id: &ua::NodeId,
    refs: &DetachedTypeRefs,
) -> Result<()> {
    for subtype in &refs.subtypes {
        server
            .add_reference(
                node_id,
                &ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                &subtype.clone().into(),
                true,
            )
            .with_context(|| format!("恢复类型节点 {node_id} 的子类型引用失败"))?;
    }
    for instance in &refs.instances {
        server
            .add_reference(
                instance,
                &ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION),
                &node_id.clone().into(),
                true,
            )
            .with_context(|| format!("恢复类型节点 {node_id} 的实例引用失败"))?;
    }
    Ok(())
}

/// 在线删除自定义 EventType 节点及其字段子节点。
pub(crate) fn remove_event_type_node(
    server: &Server,
    layout: &mut NodeLayout,
    event_type: &EventTypeConfig,
) -> Result<()> {
    if let Some((_, node_id)) = layout.event_types.remove(&event_type.id) {
        detach_type_node_refs(server, &node_id)?;
        delete_has_property_children(server, &node_id);
        server
            .delete_node(&node_id)
            .with_context(|| format!("删除 EventType {} 的节点失败", event_type.id))?;
    }
    Ok(())
}

/// 在线更新自定义 EventType：DisplayName/Description 与字段集合（删除字段重加）；
/// BrowseName 变化无法原地写属性，按同 NodeId 重建类型节点并保持子类型与实例引用。
pub(crate) fn update_event_type_node(
    server: &Server,
    layout: &NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    before: &EventTypeConfig,
    after: &EventTypeConfig,
) -> Result<()> {
    let Some((ns, node_id)) = layout.event_types.get(&after.id).cloned() else {
        return Ok(());
    };
    if before.browse_name() != after.browse_name() {
        let super_type = event_type_super_node(
            &layout.event_types,
            points_after,
            ns,
            after.super_type.as_deref(),
            &after.id,
        )?;
        let detached = detach_type_node_refs(server, &node_id)?;
        delete_has_property_children(server, &node_id);
        server
            .delete_node(&node_id)
            .with_context(|| format!("重建 EventType {} 前删除旧节点失败", after.id))?;
        add_event_type_registered(server, ns, super_type, after)?;
        restore_type_node_refs(server, &node_id, &detached)?;
        return Ok(());
    }
    if before.display_name != after.display_name {
        let display_name = ua::LocalizedText::new("zh-CN", &after.display_name)?;
        server
            .write_display_name(&node_id, &display_name)
            .with_context(|| format!("更新 EventType {} 的 DisplayName 失败", after.id))?;
    }
    if before.description != after.description {
        let description =
            ua::LocalizedText::new("zh-CN", after.description.as_deref().unwrap_or_default())?;
        server
            .write_description(&node_id, &description)
            .with_context(|| format!("更新 EventType {} 的 Description 失败", after.id))?;
    }
    if before.super_type != after.super_type {
        let old_super = resolve_old_type_super_node(
            layout,
            &layout.event_types,
            |text| points_before.event_type_by_reference(text).is_some(),
            before.namespace.as_deref(),
            before.super_type.as_deref(),
            UA_NS0ID_BASEEVENTTYPE,
            "EventType",
            &after.id,
            ns,
        )?;
        let new_super = event_type_super_node(
            &layout.event_types,
            points_after,
            ns,
            after.super_type.as_deref(),
            &after.id,
        )?;
        if old_super != new_super {
            server
                .delete_reference_if_exists(
                    &old_super,
                    &ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                    &node_id.clone().into(),
                    true,
                    true,
                )
                .with_context(|| format!("移除 EventType {} 的旧父类型引用失败", after.id))?;
            server
                .add_reference(
                    &new_super,
                    &ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                    &node_id.clone().into(),
                    true,
                )
                .with_context(|| format!("添加 EventType {} 的新父类型引用失败", after.id))?;
        }
    }
    if before.fields != after.fields {
        delete_has_property_children(server, &node_id);
        add_event_type_fields(server, ns, &node_id, after)?;
    }
    Ok(())
}

fn add_event_type_fields(
    server: &Server,
    ns: u16,
    type_node_id: &ua::NodeId,
    event_type: &EventTypeConfig,
) -> Result<()> {
    for field in &event_type.fields {
        let data_type = ua::NodeId::ns0(match field.data_type {
            EventFieldType::Boolean => UA_NS0ID_BOOLEAN,
            EventFieldType::Int32 | EventFieldType::Int32Array => UA_NS0ID_INT32,
            EventFieldType::Int64 => UA_NS0ID_INT64,
            EventFieldType::Double | EventFieldType::DoubleArray => UA_NS0ID_DOUBLE,
            EventFieldType::String => UA_NS0ID_STRING,
        });
        let value_rank = if field.data_type.is_array() { 1 } else { -1 };
        let display_name = ua::LocalizedText::new("zh-CN", &field.name)?;
        let mut attributes = ua::VariableAttributes::default()
            .with_data_type(&data_type)
            .with_value_rank(value_rank)
            .with_access_level(&ua::AccessLevelType::NONE.with_current_read(true))
            .with_display_name(&display_name);
        if value_rank == 1 {
            attributes = attributes.with_array_dimensions(&[0]);
        }
        if let Some(description) = field.description.as_deref() {
            attributes =
                attributes.with_description(&ua::LocalizedText::new("zh-CN", description)?);
        }
        let field_node_id = ua::NodeId::string(ns, &format!("{}.{}", event_type.id, field.name));
        let added = server
            .add_variable_node(VariableNode {
                requested_new_node_id: Some(field_node_id),
                parent_node_id: type_node_id.clone(),
                reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASPROPERTY),
                browse_name: ua::QualifiedName::new(0, &field.name),
                type_definition: ua::NodeId::ns0(UA_NS0ID_PROPERTYTYPE),
                attributes,
            })
            .with_context(|| {
                format!("注册 EventType {} 字段 {} 失败", event_type.id, field.name)
            })?;
        server
            .add_reference(
                &added,
                &ua::NodeId::ns0(UA_NS0ID_HASMODELLINGRULE),
                &ua::ExpandedNodeId::numeric(0, UA_NS0ID_MODELLINGRULE_MANDATORY),
                true,
            )
            .with_context(|| {
                format!(
                    "添加 EventType {} 字段 {} 的 ModellingRule 失败",
                    event_type.id, field.name
                )
            })?;
    }
    Ok(())
}

/// 创建一个 Server 实例：注册命名空间、诊断节点、对象层级与点位节点。
/// 多个实例共享同一个 `PointStore`。
#[allow(clippy::too_many_arguments)]
pub(crate) fn configure_server(
    connection_id: &str,
    opcua: &OpcuaConfig,
    points: &PointsConfig,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
    history: &HistorySlot,
    write_back: Option<&comm_core::WriteBackQueue>,
) -> Result<ServerRuntime> {
    let endpoint = opcua.endpoint.trim();

    if !endpoint.starts_with("opc.tcp://") {
        anyhow::bail!("无效的 OPC UA Endpoint: {endpoint}");
    }
    if opcua.namespace_uris.is_empty() {
        anyhow::bail!("连接 {connection_id} 未配置 namespace_uris");
    }

    // 端点视角的校验：同一份 points.toml 可按不同 URI 子集暴露给多个端点。
    for warning in
        comm_points::validate_namespaces_for_endpoint(points, &opcua.namespace_uris, connection_id)?
    {
        comm_core::log_err!("[Server:{connection_id}] {warning}");
    }

    let security = SecuritySettings::from_config(opcua)?;
    let reliability =
        crate::reliability::ReliabilitySettings::from_config(opcua.reliability.as_ref())
            .context("解析 Server reliability 配置失败")?;
    let global_freshness = reliability.stale_after;
    let freshness = build_freshness_table(points, global_freshness);
    let authorization = Authorization::from_config(&security, points)?.map(Arc::new);
    let (server, runner) = build_server(endpoint, &security, authorization.as_deref())?;
    // 始终安装历史回调：关闭时回调返回不支持，开启/关闭可在热重载中在线切换。
    history::install(&server, history, authorization.is_some());

    // 注册全部声明命名空间；首项是主命名空间，诊断节点固定挂主 ns。
    let ns_list: Vec<u16> = opcua
        .namespace_uris
        .iter()
        .map(|uri| server.add_namespace(uri))
        .collect();
    let main_ns = ns_list[0];
    let primary = opcua.primary_namespace();

    // 诊断对象：所有内部指标集中在这里，并由 browse_tree 整体排除，
    // 避免混入业务点位发现与订阅。值由后台线程每秒刷新。
    let diagnostics_name = ua::LocalizedText::new("zh-CN", "ServerDiagnostics")?;
    let diagnostics_parent = server.add_object_node(ObjectNode {
        requested_new_node_id: Some(ua::NodeId::string(main_ns, crate::DIAGNOSTICS_OBJECT_ID)),
        parent_node_id: ua::NodeId::ns0(UA_NS0ID_OBJECTSFOLDER),
        reference_type_id: ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
        browse_name: ua::QualifiedName::new(main_ns, "ServerDiagnostics"),
        type_definition: ua::NodeId::ns0(UA_NS0ID_BASEOBJECTTYPE),
        attributes: ua::ObjectAttributes::default().with_display_name(&diagnostics_name),
    })?;

    let session_count = add_diagnostic_node(
        &server,
        main_ns,
        &diagnostics_parent,
        crate::SESSION_COUNT_NODE_ID,
        "ClientSessionCount",
        UA_NS0ID_UINT32,
    )?;
    let uptime = add_diagnostic_node(
        &server,
        main_ns,
        &diagnostics_parent,
        crate::UPTIME_NODE_ID,
        "ServerUptimeSeconds",
        UA_NS0ID_UINT64,
    )?;
    let point_count = add_diagnostic_node(
        &server,
        main_ns,
        &diagnostics_parent,
        crate::POINT_COUNT_NODE_ID,
        "ServerPointCount",
        UA_NS0ID_UINT32,
    )?;
    let simulation_updates = add_diagnostic_node(
        &server,
        main_ns,
        &diagnostics_parent,
        crate::SIMULATION_UPDATES_NODE_ID,
        "SimulationUpdates",
        UA_NS0ID_UINT64,
    )?;
    let external_writes = add_diagnostic_node(
        &server,
        main_ns,
        &diagnostics_parent,
        crate::EXTERNAL_WRITES_NODE_ID,
        "ExternalWrites",
        UA_NS0ID_UINT64,
    )?;
    let write_rejects = add_diagnostic_node(
        &server,
        main_ns,
        &diagnostics_parent,
        crate::WRITE_REJECTS_NODE_ID,
        "WriteRejects",
        UA_NS0ID_UINT64,
    )?;
    let method_calls = add_diagnostic_node(
        &server,
        main_ns,
        &diagnostics_parent,
        crate::METHOD_CALLS_NODE_ID,
        "MethodCalls",
        UA_NS0ID_UINT64,
    )?;
    let method_rejects = add_diagnostic_node(
        &server,
        main_ns,
        &diagnostics_parent,
        crate::METHOD_REJECTS_NODE_ID,
        "MethodRejects",
        UA_NS0ID_UINT64,
    )?;
    let event_triggers = add_diagnostic_node(
        &server,
        main_ns,
        &diagnostics_parent,
        crate::EVENT_TRIGGERS_NODE_ID,
        "EventTriggers",
        UA_NS0ID_UINT64,
    )?;

    // 点位数在启动后不变，只写一次；其余指标由诊断线程刷新。
    server.write_value(
        &point_count,
        &ua::Variant::scalar(ua::UInt32::new(
            u32::try_from(points.points.len()).unwrap_or(u32::MAX),
        )),
    )?;
    // 先写 0 保证诊断线程第一次刷新前也能读到完整指标，TUI 不必等下一轮心跳。
    for node in [
        &uptime,
        &simulation_updates,
        &external_writes,
        &write_rejects,
        &method_calls,
        &method_rejects,
        &event_triggers,
    ] {
        write_u64(&server, node, 0);
    }

    // 只有被事件规则引用的事件源对象才打开 EventNotifier，避免所有对象都允许订阅事件。
    let event_source_ids: HashSet<&str> = points
        .events
        .iter()
        .map(|event| event.source.as_str())
        .collect();

    // 枚举类型：在声明命名空间下建 Enumeration 子类型 DataType 节点 + EnumStrings。
    // 命名空间未在该端点暴露时整条跳过，与对象/点位规则一致。
    let mut enum_nodes: EnumNodeIndex = HashMap::new();
    for enum_config in &points.enums {
        let Some(ns) = resolve_node_namespace(
            enum_config.namespace.as_deref(),
            primary,
            &opcua.namespace_uris,
            &ns_list,
        ) else {
            continue;
        };
        let node_id = ua::NodeId::string(ns, &enum_config.id);
        let display_name = ua::LocalizedText::new("zh-CN", &enum_config.display_name)?;
        let attributes = ua::DataTypeAttributes::default().with_display_name(&display_name);
        server
            .add_data_type_node(DataTypeNode {
                requested_new_node_id: Some(node_id.clone()),
                parent_node_id: ua::NodeId::ns0(UA_NS0ID_ENUMERATION),
                reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                browse_name: ua::QualifiedName::new(ns, enum_config.browse_name()),
                attributes,
            })
            .with_context(|| format!("注册枚举类型 {} 失败", enum_config.id))?;

        // 注册枚举的 UA_DataType：客户端写入的 Int32 会被调整成该枚举类型，
        // 同时 DataTypeDefinition 属性可读（UaExpert 1.04 据此显示 EnumDefinition）。
        let mut ordered: Vec<&comm_points::EnumVariantConfig> =
            enum_config.variants.iter().collect();
        ordered.sort_by_key(|variant| variant.value);
        let fields = ordered
            .iter()
            .map(|variant| {
                let label = variant.display_name.as_deref().unwrap_or(&variant.name);
                ua::EnumField::new(&variant.name, variant.value, label, label)
                    .with_context(|| format!("构造枚举 {} 的字段失败", enum_config.id))
            })
            .collect::<Result<Vec<_>>>()?;
        let definition = ua::EnumDefinition::new(ua::Array::from_slice(&fields));
        let description = ua::EnumDescription::new_enumeration(
            node_id.clone(),
            ua::QualifiedName::new(ns, enum_config.browse_name()),
            definition,
        );
        server
            .add_data_type_from_description(&ua::ExtensionObject::new(&description))
            .with_context(|| format!("注册枚举类型 {} 的自定义类型失败", enum_config.id))?;
        let custom_type = server
            .find_custom_data_type(&node_id)
            .with_context(|| format!("注册后找不到枚举类型 {} 的 UA_DataType", enum_config.id))?;

        // EnumValues 支持任意 int32 取值；EnumStrings 只适用于 0..n-1 连续取值。
        add_enum_values_property(&server, ns, &node_id, &enum_config.id, &ordered)?;
        if enum_values_are_contiguous(&ordered) {
            add_enum_strings_property(&server, ns, &node_id, &enum_config.id, &ordered)?;
        }
        enum_nodes.insert(enum_config.id.clone(), (ns, node_id, custom_type));
    }

    // 配置级 Structure DataType：DataType 节点 + 默认二进制编码节点 + StructureDescription 注册。
    // super_type 可引用配置内同类结构类型，按依赖顺序创建；所属 namespace 未暴露时跳过
    // （validator 已输出 warning）。
    let mut struct_types: HashMap<String, (u16, ua::NodeId, StructureSpec)> = HashMap::new();
    let mut skipped_structs: HashSet<String> = HashSet::new();
    let mut pending_structs: Vec<&comm_points::StructTypeConfig> =
        points.struct_types.iter().collect();
    while !pending_structs.is_empty() {
        let before = pending_structs.len();
        let mut unresolved = Vec::new();
        for struct_type in pending_structs {
            if skipped_structs.contains(&struct_type.id) {
                continue;
            }
            let Some(ns) = resolve_node_namespace(
                struct_type.namespace.as_deref(),
                primary,
                &opcua.namespace_uris,
                &ns_list,
            ) else {
                skipped_structs.insert(struct_type.id.clone());
                continue;
            };
            let super_type = match struct_type.super_type.as_deref() {
                None => ua::NodeId::ns0(UA_NS0ID_STRUCTURE),
                Some(text) => {
                    if let Some(parent) = points.struct_type_by_reference(text) {
                        if let Some((super_ns, super_node, _)) = struct_types.get(&parent.id) {
                            anyhow::ensure!(
                                *super_ns == ns,
                                "StructType {} 与父类型 {} 的 namespace 不一致",
                                struct_type.id,
                                parent.id
                            );
                            super_node.clone()
                        } else if skipped_structs.contains(&parent.id) {
                            skipped_structs.insert(struct_type.id.clone());
                            continue;
                        } else {
                            unresolved.push(struct_type);
                            continue;
                        }
                    } else {
                        text.parse::<ua::NodeId>().with_context(|| {
                            format!(
                                "StructType {} 的 super_type 无法解析: {text}",
                                struct_type.id
                            )
                        })?
                    }
                }
            };
            let (node_id, spec) =
                add_struct_type_registered(&server, ns, super_type, struct_type, &enum_nodes)?;
            struct_types.insert(struct_type.id.clone(), (ns, node_id, spec));
        }
        anyhow::ensure!(
            unresolved.len() < before,
            "StructType super_type 无法解析：父类型不存在或存在循环依赖"
        );
        pending_structs = unresolved;
    }

    let enum_configs: HashMap<String, EnumConfig> = points
        .enums
        .iter()
        .map(|item| (item.id.clone(), item.clone()))
        .collect();
    let struct_configs: HashMap<String, StructTypeConfig> = points
        .struct_types
        .iter()
        .map(|item| (item.id.clone(), item.clone()))
        .collect();
    let type_member_resolver = TypeMemberResolver {
        enum_nodes: &enum_nodes,
        enum_configs: &enum_configs,
        struct_types: &struct_types,
        struct_configs: &struct_configs,
    };

    // 配置级类型定义：ObjectType / VariableType 节点挂在各自 super_type 下（HasSubtype）。
    // super_type 可引用配置内同类类型，按依赖顺序创建；所属 namespace 未暴露时跳过
    // （validator 已输出 warning），引用它的对象/点位在下面也会被跳过。
    let mut object_types: HashMap<String, (u16, ua::NodeId)> = HashMap::new();
    let mut skipped_object_types: HashSet<String> = HashSet::new();
    let mut pending_types: Vec<&comm_points::ObjectTypeConfig> =
        points.object_types.iter().collect();
    while !pending_types.is_empty() {
        let before = pending_types.len();
        let mut unresolved = Vec::new();
        for object_type in pending_types {
            if skipped_object_types.contains(&object_type.id) {
                continue;
            }
            let Some(ns) = resolve_node_namespace(
                object_type.namespace.as_deref(),
                primary,
                &opcua.namespace_uris,
                &ns_list,
            ) else {
                skipped_object_types.insert(object_type.id.clone());
                continue;
            };
            let super_type = match object_type.super_type.as_deref() {
                None => ua::NodeId::ns0(UA_NS0ID_BASEOBJECTTYPE),
                Some(text) => {
                    if let Some(parent) = points.object_type_by_reference(text) {
                        if let Some((super_ns, super_node)) = object_types.get(&parent.id) {
                            anyhow::ensure!(
                                *super_ns == ns,
                                "ObjectType {} 与父类型 {} 的 namespace 不一致",
                                object_type.id,
                                parent.id
                            );
                            super_node.clone()
                        } else if skipped_object_types.contains(&parent.id) {
                            skipped_object_types.insert(object_type.id.clone());
                            continue;
                        } else {
                            unresolved.push(object_type);
                            continue;
                        }
                    } else {
                        text.parse::<ua::NodeId>().with_context(|| {
                            format!(
                                "ObjectType {} 的 super_type 无法解析: {text}",
                                object_type.id
                            )
                        })?
                    }
                }
            };
            let display_name = ua::LocalizedText::new("zh-CN", &object_type.display_name)?;
            let mut attributes = ua::ObjectTypeAttributes::default()
                .with_display_name(&display_name)
                .with_is_abstract(object_type.is_abstract);
            if let Some(description) = object_type.description.as_deref() {
                attributes =
                    attributes.with_description(&ua::LocalizedText::new("zh-CN", description)?);
            }
            let node_id = ua::NodeId::string(ns, &object_type.id);
            server
                .add_node(
                    Node::new(
                        super_type,
                        ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                        ua::QualifiedName::new(ns, object_type.browse_name()),
                        attributes,
                    )
                    .with_requested_new_node_id(node_id.clone()),
                )
                .with_context(|| format!("注册 ObjectType {} 失败", object_type.id))?;
            for member in &object_type.members {
                add_type_member(
                    &server,
                    ns,
                    &node_id,
                    &object_type.id,
                    member,
                    &type_member_resolver,
                )?;
            }
            object_types.insert(object_type.id.clone(), (ns, node_id));
        }
        anyhow::ensure!(
            unresolved.len() < before,
            "ObjectType super_type 无法解析：父类型不存在或存在循环依赖"
        );
        pending_types = unresolved;
    }

    // 配置级自定义 EventType：挂在 super_type（缺省 BaseEventType）下的 HasSubtype，
    // 每个字段是 ns0 BrowseName 的 HasProperty 属性节点并带 Mandatory 规则。
    let mut event_type_nodes: HashMap<String, (u16, ua::NodeId)> = HashMap::new();
    let mut event_types: HashMap<String, ua::NodeId> = HashMap::new();
    let mut skipped_event_types: HashSet<String> = HashSet::new();
    let mut pending_event_types: Vec<&comm_points::EventTypeConfig> =
        points.event_types.iter().collect();
    while !pending_event_types.is_empty() {
        let before = pending_event_types.len();
        let mut unresolved = Vec::new();
        for event_type in pending_event_types {
            if skipped_event_types.contains(&event_type.id) {
                continue;
            }
            let Some(ns) = resolve_node_namespace(
                event_type.namespace.as_deref(),
                primary,
                &opcua.namespace_uris,
                &ns_list,
            ) else {
                skipped_event_types.insert(event_type.id.clone());
                continue;
            };
            let super_type = match event_type.super_type.as_deref() {
                None => ua::NodeId::ns0(UA_NS0ID_BASEEVENTTYPE),
                Some(text) => {
                    if let Some(parent) = points.event_type_by_reference(text) {
                        if let Some((super_ns, super_node)) = event_type_nodes.get(&parent.id) {
                            anyhow::ensure!(
                                *super_ns == ns,
                                "EventType {} 与父类型 {} 的 namespace 不一致",
                                event_type.id,
                                parent.id
                            );
                            super_node.clone()
                        } else if skipped_event_types.contains(&parent.id) {
                            skipped_event_types.insert(event_type.id.clone());
                            continue;
                        } else {
                            unresolved.push(event_type);
                            continue;
                        }
                    } else {
                        text.parse::<ua::NodeId>().with_context(|| {
                            format!("EventType {} 的 super_type 无法解析: {text}", event_type.id)
                        })?
                    }
                }
            };
            let node_id = ua::NodeId::string(ns, &event_type.id);
            add_event_type_registered(&server, ns, super_type, event_type)?;
            event_type_nodes.insert(event_type.id.clone(), (ns, node_id.clone()));
            event_types.insert(event_type.id.clone(), node_id);
        }
        anyhow::ensure!(
            unresolved.len() < before,
            "EventType super_type 无法解析：父类型不存在或存在循环依赖"
        );
        pending_event_types = unresolved;
    }

    let mut variable_types: HashMap<String, (u16, ua::NodeId)> = HashMap::new();
    let mut skipped_variable_types: HashSet<String> = HashSet::new();
    let mut pending_types: Vec<&comm_points::VariableTypeConfig> =
        points.variable_types.iter().collect();
    while !pending_types.is_empty() {
        let before = pending_types.len();
        let mut unresolved = Vec::new();
        for variable_type in pending_types {
            if skipped_variable_types.contains(&variable_type.id) {
                continue;
            }
            let Some(ns) = resolve_node_namespace(
                variable_type.namespace.as_deref(),
                primary,
                &opcua.namespace_uris,
                &ns_list,
            ) else {
                skipped_variable_types.insert(variable_type.id.clone());
                continue;
            };
            let super_type = match variable_type.super_type.as_deref() {
                None => ua::NodeId::ns0(UA_NS0ID_BASEDATAVARIABLETYPE),
                Some(text) => {
                    if let Some(parent) = points.variable_type_by_reference(text) {
                        if let Some((super_ns, super_node)) = variable_types.get(&parent.id) {
                            anyhow::ensure!(
                                *super_ns == ns,
                                "VariableType {} 与父类型 {} 的 namespace 不一致",
                                variable_type.id,
                                parent.id
                            );
                            super_node.clone()
                        } else if skipped_variable_types.contains(&parent.id) {
                            skipped_variable_types.insert(variable_type.id.clone());
                            continue;
                        } else {
                            unresolved.push(variable_type);
                            continue;
                        }
                    } else {
                        text.parse::<ua::NodeId>().with_context(|| {
                            format!(
                                "VariableType {} 的 super_type 无法解析: {text}",
                                variable_type.id
                            )
                        })?
                    }
                }
            };
            let node_id = ua::NodeId::string(ns, &variable_type.id);
            add_variable_type_node(
                &server,
                ns,
                super_type,
                variable_type,
                &type_member_resolver,
            )?;
            variable_types.insert(variable_type.id.clone(), (ns, node_id));
        }
        anyhow::ensure!(
            unresolved.len() < before,
            "VariableType super_type 无法解析：父类型不存在或存在循环依赖"
        );
        pending_types = unresolved;
    }

    // 创建 OPC UA Object 节点：按父子依赖分层，父对象必须先创建。
    // 值里的 u16 是该对象自身的 namespace 索引；未暴露的对象整棵子树跳过。
    let mut objects: HashMap<String, (u16, ua::NodeId)> = HashMap::new();
    let mut skipped_objects: HashSet<String> = HashSet::new();
    let mut pending: Vec<_> = points.objects.iter().collect();

    while !pending.is_empty() {
        let before = pending.len();
        let mut unresolved = Vec::new();

        for object in pending {
            if skipped_objects.contains(&object.id) {
                continue;
            }
            let Some(ns) = resolve_node_namespace(
                object.namespace.as_deref(),
                primary,
                &opcua.namespace_uris,
                &ns_list,
            ) else {
                // 具体 warning 已由 validate_namespaces_for_endpoint 输出。
                skipped_objects.insert(object.id.clone());
                continue;
            };

            let parent_node_id = match object.parent.as_deref() {
                None => ua::NodeId::ns0(UA_NS0ID_OBJECTSFOLDER),
                Some(parent) => match objects.get(parent) {
                    Some((parent_ns, node_id)) => {
                        anyhow::ensure!(
                            *parent_ns == ns,
                            "Object {} 与父对象 {} 的 namespace 不一致",
                            object.id,
                            parent
                        );
                        node_id.clone()
                    }
                    None if skipped_objects.contains(parent) => {
                        skipped_objects.insert(object.id.clone());
                        continue;
                    }
                    None => {
                        unresolved.push(object);
                        continue;
                    }
                },
            };

            let display_name = ua::LocalizedText::new("zh-CN", &object.display_name)?;

            // 自定义 ObjectType：可引用配置内 [[object_types]] 的 id 或按标识符映射的字符串 NodeId，也可填外部 NodeId 文本。
            let type_definition = match object.type_definition.as_deref() {
                None => ua::NodeId::ns0(UA_NS0ID_BASEOBJECTTYPE),
                Some(text) => {
                    if let Some(parent) = points.object_type_by_reference(text) {
                        if let Some((type_ns, type_node_id)) = object_types.get(&parent.id) {
                            anyhow::ensure!(
                                *type_ns == ns,
                                "Object {} 与类型 {} 的 namespace 不一致",
                                object.id,
                                parent.id
                            );
                            type_node_id.clone()
                        } else {
                            // 类型定义所在 ns 未暴露，对象无法注册；子节点随父对象一起跳过。
                            skipped_objects.insert(object.id.clone());
                            continue;
                        }
                    } else {
                        text.parse().with_context(|| {
                            format!("Object {} 的 type_definition 无法解析: {text}", object.id)
                        })?
                    }
                }
            };

            let mut attributes = ua::ObjectAttributes::default().with_display_name(&display_name);
            if event_source_ids.contains(object.id.as_str()) {
                attributes = super::events::with_event_notifier(attributes);
            }

            let node_id = server.add_object_node(ObjectNode {
                requested_new_node_id: Some(ua::NodeId::string(ns, &object.id)),
                parent_node_id,
                reference_type_id: ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
                browse_name: ua::QualifiedName::new(ns, &object.browse_name),
                type_definition,
                attributes,
            })?;

            if let Some(description) = object.description.as_deref() {
                add_text_property(
                    &server,
                    ns,
                    &node_id,
                    &object.id,
                    crate::PROPERTY_DESCRIPTION,
                    description,
                )?;
            }

            objects.insert(object.id.clone(), (ns, node_id));
        }

        // 校验会拦截缺失父对象和环；这里防御配置绕过校验的情况，避免死循环。
        anyhow::ensure!(
            unresolved.len() < before,
            "对象层级无法解析：父对象不存在或存在循环依赖"
        );
        pending = unresolved;
    }

    // View 的引用目标：对象和点位都在这里按配置 ID 登记。
    // 自定义 View 不改变节点原有父子关系，只额外加一条 Organizes 引用。
    let mut view_nodes: HashMap<String, (u16, ua::NodeId)> = objects.clone();

    // Methods 挂在对象下，先于点位变量注册；回调经 write_external 写 PointStore。
    super::methods::register_methods(
        &server,
        &opcua.namespace_uris,
        &ns_list,
        &points.methods,
        points,
        &objects,
        &skipped_objects,
        point_store,
        write_stats,
        write_back,
        authorization.as_deref(),
        history,
    )?;

    let layout = NodeLayout {
        primary: primary.to_owned(),
        namespace_uris: opcua.namespace_uris.clone(),
        ns_list: ns_list.clone(),
        objects: objects.clone(),
        skipped_objects: skipped_objects.clone(),
        enum_nodes: enum_nodes.clone(),
        enum_configs,
        struct_types: struct_types.clone(),
        struct_configs,
        variable_types: variable_types.clone(),
        object_types: object_types.clone(),
        event_types: event_type_nodes,
        global_freshness,
        freshness,
    };

    // 创建 OPC UA Variable 节点（读写都由 PointDataSource 回调处理）
    // 注意：不要再对这类节点调用 server.write_value()，它会回调 DataSource::write，
    // 造成 PointStore.update → 回写 → update 的死循环。
    for point in &points.points {
        if let Some(node) = register_point_node(
            &server,
            &layout,
            points,
            point,
            point_store,
            write_stats,
            write_back,
            history,
            authorization.as_deref(),
        )? {
            view_nodes.insert(point.id.clone(), node);
        }
    }

    // 自定义 View：节点挂在标准 Views 文件夹下，子节点通过 Organizes 引用暴露。
    // open62541 的 Browse 不支持 viewId 过滤，客户端要按 View 节点本身浏览。
    for view in &points.views {
        let Some(ns) = resolve_node_namespace(
            view.namespace.as_deref(),
            primary,
            &opcua.namespace_uris,
            &ns_list,
        ) else {
            continue;
        };
        // 目标全部未暴露时整条 View 跳过（validator 已给出 warning），不能阻断启动。
        // 只要存在已暴露目标，就必须同 ns；跨 ns 不能静默跳过，否则 T12 会被掩盖。
        let has_exposed_target = view
            .nodes
            .iter()
            .any(|target| view_nodes.contains_key(target));
        if !has_exposed_target {
            continue;
        }
        for target in &view.nodes {
            let Some((target_ns, _)) = view_nodes.get(target) else {
                continue;
            };
            anyhow::ensure!(
                *target_ns == ns,
                "View {} 与目标节点 {} 的 namespace 不一致（{} != {}）",
                view.id,
                target,
                target_ns,
                ns
            );
        }
        let view_node_id = ua::NodeId::string(ns, &view.id);
        let display_name = ua::LocalizedText::new("zh-CN", &view.display_name)?;
        let attributes = ua::ViewAttributes::default().with_display_name(&display_name);
        let node = Node::new(
            ua::NodeId::ns0(UA_NS0ID_VIEWSFOLDER),
            ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
            ua::QualifiedName::new(ns, view.browse_name()),
            attributes,
        )
        .with_requested_new_node_id(view_node_id.clone());

        let added = server
            .add_node(node)
            .with_context(|| format!("注册 View {} 失败", view.id))?;

        for target in &view.nodes {
            let Some((target_ns, target_node)) = view_nodes.get(target) else {
                continue;
            };
            anyhow::ensure!(
                *target_ns == ns,
                "View {} 与目标节点 {} 的 namespace 不一致",
                view.id,
                target
            );
            server
                .add_reference(
                    &added,
                    &ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
                    &target_node.clone().into(),
                    true,
                )
                .with_context(|| format!("View {} 添加引用 {} 失败", view.id, target))?;
        }

        if let Some(description) = view.description.as_deref() {
            add_text_property(
                &server,
                ns,
                &view_node_id,
                &view.id,
                "Description",
                description,
            )?;
        }
    }

    let event_sources = points
        .events
        .iter()
        .filter_map(|event| {
            objects
                .get(&event.source)
                .map(|(_, node_id)| (event.source.clone(), node_id.clone()))
        })
        .collect();

    Ok(ServerRuntime {
        server,
        runner,
        diagnostics: DiagnosticsNodes {
            session_count,
            point_count,
            uptime,
            simulation_updates,
            external_writes,
            write_rejects,
            method_calls,
            method_rejects,
            event_triggers,
        },
        authorization,
        event_sources,
        event_types,
        _history: Arc::clone(history),
        layout,
    })
}

/// 在线注册单个 Object 节点及其 Description 属性（增量热更新使用）。
///
/// 父对象必须已经在 `layout.objects` 中，或父对象在 `skipped_objects` 中（子对象一并跳过）。
pub(crate) fn register_object_node(
    server: &Server,
    layout: &mut NodeLayout,
    object: &ObjectConfig,
    points: &PointsConfig,
) -> Result<()> {
    if layout.skipped_objects.contains(&object.id) {
        return Ok(());
    }
    let Some(ns) = resolve_node_namespace(
        object.namespace.as_deref(),
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    ) else {
        layout.skipped_objects.insert(object.id.clone());
        return Ok(());
    };
    let parent_node_id = match object.parent.as_deref() {
        None => ua::NodeId::ns0(UA_NS0ID_OBJECTSFOLDER),
        Some(parent) => match layout.objects.get(parent) {
            Some((parent_ns, node_id)) => {
                anyhow::ensure!(
                    *parent_ns == ns,
                    "Object {} 与父对象 {} 的 namespace 不一致",
                    object.id,
                    parent
                );
                node_id.clone()
            }
            None if layout.skipped_objects.contains(parent) => {
                layout.skipped_objects.insert(object.id.clone());
                return Ok(());
            }
            None => anyhow::bail!("Object {} 的父对象 {} 尚未注册", object.id, parent),
        },
    };
    let Some(type_definition) = resolve_object_type_node(layout, points, object, ns)? else {
        layout.skipped_objects.insert(object.id.clone());
        return Ok(());
    };
    let display_name = ua::LocalizedText::new("zh-CN", &object.display_name)?;
    let mut attributes = ua::ObjectAttributes::default().with_display_name(&display_name);
    if points.events.iter().any(|event| event.source == object.id) {
        attributes = super::events::with_event_notifier(attributes);
    }
    let node_id = server
        .add_object_node(ObjectNode {
            requested_new_node_id: Some(ua::NodeId::string(ns, &object.id)),
            parent_node_id,
            reference_type_id: ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
            browse_name: ua::QualifiedName::new(ns, &object.browse_name),
            type_definition,
            attributes,
        })
        .with_context(|| format!("注册 Object {} 失败", object.id))?;
    if let Some(description) = object.description.as_deref() {
        add_text_property(
            server,
            ns,
            &node_id,
            &object.id,
            crate::PROPERTY_DESCRIPTION,
            description,
        )?;
    }
    layout.objects.insert(object.id.clone(), (ns, node_id));
    Ok(())
}

/// 解析对象 `type_definition` 对应的类型节点；配置内 ObjectType 支持按标识符映射的字符串
/// NodeId，引用类型被跳过时返回 None。
fn resolve_object_type_node(
    layout: &NodeLayout,
    points: &PointsConfig,
    object: &ObjectConfig,
    object_ns: u16,
) -> Result<Option<ua::NodeId>> {
    match object.type_definition.as_deref() {
        None => Ok(Some(ua::NodeId::ns0(UA_NS0ID_BASEOBJECTTYPE))),
        Some(text) => {
            if let Some(parent) = points.object_type_by_reference(text) {
                let Some((type_ns, type_node_id)) = layout.object_types.get(&parent.id) else {
                    return Ok(None);
                };
                anyhow::ensure!(
                    *type_ns == object_ns,
                    "Object {} 与类型 {} 的 namespace 不一致",
                    object.id,
                    parent.id
                );
                Ok(Some(type_node_id.clone()))
            } else {
                Ok(Some(text.parse().with_context(|| {
                    format!("Object {} 的 type_definition 无法解析: {text}", object.id)
                })?))
            }
        }
    }
}

fn resolve_object_parent_node(
    layout: &NodeLayout,
    object: &ObjectConfig,
    object_ns: u16,
) -> Result<ua::NodeId> {
    match object.parent.as_deref() {
        None => Ok(ua::NodeId::ns0(UA_NS0ID_OBJECTSFOLDER)),
        Some(parent) => match layout.objects.get(parent) {
            Some((parent_ns, node_id)) => {
                anyhow::ensure!(
                    *parent_ns == object_ns,
                    "Object {} 与父对象 {} 的 namespace 不一致",
                    object.id,
                    parent
                );
                Ok(node_id.clone())
            }
            None if layout.skipped_objects.contains(parent) => {
                anyhow::bail!("Object {} 的父对象 {} 已被跳过", object.id, parent)
            }
            None => anyhow::bail!("Object {} 的父对象 {} 尚未注册", object.id, parent),
        },
    }
}

/// 解析旧对象当前实际持有的类型定义引用节点；布局中已迁移的同名旧类型优先使用迁移后 NodeId。
fn resolve_old_object_type_node(
    layout: &NodeLayout,
    points_before: &PointsConfig,
    before: &ObjectConfig,
    fallback_ns: u16,
) -> Result<ua::NodeId> {
    match before.type_definition.as_deref() {
        None => Ok(ua::NodeId::ns0(UA_NS0ID_BASEOBJECTTYPE)),
        Some(text) => {
            if let Some(parent) = points_before.object_type_by_reference(text) {
                if let Some((_, node_id)) = layout.object_types.get(&parent.id) {
                    return Ok(node_id.clone());
                }
                let ns = old_config_namespace(layout, before.namespace.as_deref(), fallback_ns);
                return Ok(ua::NodeId::string(ns, &parent.id));
            }
            text.parse::<ua::NodeId>().with_context(|| {
                format!("Object {} 的 type_definition 无法解析: {text}", before.id)
            })
        }
    }
}

/// 解析旧对象当前父引用所在的父对象节点：按旧配置命名空间定位，父对象可能已迁移或删除。
fn resolve_old_object_parent_node(
    layout: &NodeLayout,
    before: &ObjectConfig,
    fallback_ns: u16,
) -> ua::NodeId {
    match before.parent.as_deref() {
        None => ua::NodeId::ns0(UA_NS0ID_OBJECTSFOLDER),
        Some(parent) => {
            let ns = old_config_namespace(layout, before.namespace.as_deref(), fallback_ns);
            ua::NodeId::string(ns, parent)
        }
    }
}

/// 在线更新已注册 Object 的元数据、父对象引用或类型定义引用。
///
/// `namespace` 变化已在迁移阶段完成 NodeId 更新，这里校验索引一致后只处理元数据/父引用/类型引用；
/// `browse_name` 变化通过 nodestore 原位替换同 NodeId 节点并恢复引用完成，保留节点上下文、
/// EventNotifier 与客户端订阅监控项。
pub(crate) fn update_object_node(
    server: &Server,
    layout: &NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    before: &ObjectConfig,
    after: &ObjectConfig,
) -> Result<()> {
    let Some(ns) = resolve_node_namespace(
        after.namespace.as_deref(),
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    ) else {
        return Ok(());
    };
    let Some((object_ns, node_id)) = layout.objects.get(&after.id).cloned() else {
        // 被跳过的对象没有节点；纯元数据变化无需操作，切换暴露/父引用/类型由对应注册或重挂流程处理。
        if before.parent == after.parent && before.type_definition == after.type_definition {
            return Ok(());
        }
        anyhow::bail!(
            "Object {} 当前未注册，无法增量修改父对象或类型定义",
            after.id
        );
    };
    anyhow::ensure!(object_ns == ns, "Object {} 的命名空间索引变化", after.id);

    if before.browse_name != after.browse_name {
        rename_node_browse_name(
            server,
            &node_id,
            &ua::QualifiedName::new(ns, &after.browse_name),
        )?;
    }

    if before.display_name != after.display_name {
        let display_name = ua::LocalizedText::new("zh-CN", &after.display_name)?;
        server
            .write_display_name(&node_id, &display_name)
            .with_context(|| format!("更新 Object {} 的 DisplayName 失败", after.id))?;
    }

    if before.description != after.description {
        delete_meta_property(server, ns, &after.id, crate::PROPERTY_DESCRIPTION);
        if let Some(description) = after.description.as_deref() {
            add_text_property(
                server,
                ns,
                &node_id,
                &after.id,
                crate::PROPERTY_DESCRIPTION,
                description,
            )?;
        }
    }

    if before.parent != after.parent {
        let old_parent = resolve_old_object_parent_node(layout, before, ns);
        let new_parent = resolve_object_parent_node(layout, after, ns)?;
        server
            .delete_reference_if_exists(
                &old_parent,
                &ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
                &node_id.clone().into(),
                true,
                true,
            )
            .with_context(|| format!("移除 Object {} 的旧父引用失败", after.id))?;
        server
            .add_reference(
                &new_parent,
                &ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
                &node_id.clone().into(),
                true,
            )
            .with_context(|| format!("添加 Object {} 的新父引用失败", after.id))?;
    }

    if before.type_definition != after.type_definition {
        let old_type = resolve_old_object_type_node(layout, points_before, before, ns)?;
        let new_type = resolve_object_type_node(layout, points_after, after, ns)?
            .with_context(|| format!("Object {} 的新类型定义未注册或已跳过", after.id))?;
        let old_members =
            collect_object_type_members(points_before, before.type_definition.as_deref());
        let new_members =
            collect_object_type_members(points_after, after.type_definition.as_deref());
        replace_type_members(
            server,
            ns,
            &node_id,
            &after.id,
            &old_members,
            &new_members,
            &layout_member_resolver(layout),
        )?;
        server
            .delete_reference_if_exists(
                &node_id,
                &ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION),
                &old_type.into(),
                true,
                true,
            )
            .with_context(|| format!("移除 Object {} 的旧类型定义引用失败", after.id))?;
        server
            .add_reference(
                &node_id,
                &ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION),
                &new_type.into(),
                true,
            )
            .with_context(|| format!("添加 Object {} 的新类型定义引用失败", after.id))?;
    }
    Ok(())
}

/// 节点的规范化引用（方向统一为 source -> target），用于 `BrowseName` 原位替换前后摘除与恢复。
struct DetachedNodeRef {
    source: ua::NodeId,
    reference_type: ua::NodeId,
    target: ua::NodeId,
}

/// 分页浏览节点双向的全部引用。
fn collect_all_node_references(
    server: &Server,
    node_id: &ua::NodeId,
) -> Result<Vec<ua::ReferenceDescription>> {
    let description = ua::BrowseDescription::default()
        .with_node_id(node_id)
        .with_browse_direction(&ua::BrowseDirection::BOTH)
        .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_REFERENCES))
        .with_include_subtypes(true);
    let (mut references, mut continuation) = server
        .browse(4096, &description)
        .with_context(|| format!("浏览节点 {node_id} 的引用失败"))?;
    let mut all = Vec::new();
    all.append(&mut references);
    while let Some(point) = continuation {
        let (mut page, next) = server
            .browse_next(&point)
            .with_context(|| format!("继续浏览节点 {node_id} 的引用失败"))?;
        all.append(&mut page);
        continuation = next;
    }
    Ok(all)
}

/// 原位更新节点 BrowseName：先摘除全部旧引用，再用 nodestore 替换同 NodeId 节点，最后按
/// 规范化方向恢复引用（重新计算其他节点引用中缓存的目标 BrowseName 哈希）。
///
/// 相比删除后重建节点，该路径保留节点上下文、数据源回调、EventNotifier 与订阅监控项。
fn rename_node_browse_name(
    server: &Server,
    node_id: &ua::NodeId,
    browse_name: &ua::QualifiedName,
) -> Result<()> {
    let raw_references = collect_all_node_references(server, node_id)?;
    let mut detached = Vec::new();
    let mut seen = HashSet::new();
    for reference in raw_references {
        let target = reference.node_id().node_id().clone();
        if target == *node_id {
            continue;
        }
        let reference_type = reference.reference_type_id().clone();
        let (source, target) = if reference.is_forward() {
            (node_id.clone(), target)
        } else {
            (target, node_id.clone())
        };
        if seen.insert((source.clone(), reference_type.clone(), target.clone())) {
            detached.push(DetachedNodeRef {
                source,
                reference_type,
                target,
            });
        }
    }
    for reference in &detached {
        server
            .delete_reference(
                &reference.source,
                &reference.reference_type,
                &reference.target.clone().into(),
                true,
                true,
            )
            .with_context(|| format!("摘除节点 {node_id} 的旧引用失败"))?;
    }
    server
        .replace_node_browse_name(node_id, browse_name)
        .with_context(|| format!("原位更新节点 {node_id} 的 BrowseName 失败"))?;
    for reference in &detached {
        server
            .add_reference(
                &reference.source,
                &reference.reference_type,
                &reference.target.clone().into(),
                true,
            )
            .with_context(|| format!("恢复节点 {node_id} 的引用失败"))?;
    }
    Ok(())
}

/// 删除被移除对象前，先摘除仍存活但改挂到新父对象的子对象/点位层级引用。
///
/// open62541 的 `deleteNode` 会级联删除没有其他层级父引用的子节点；若子对象/点位只是
/// 改挂父对象而非被删除，需先断开旧父引用，避免被旧父对象级联删除。
pub(crate) fn detach_reparented_children_before_object_removal(
    server: &Server,
    layout: &NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    object_id: &str,
) -> Result<()> {
    let Some((parent_ns, parent_node_id)) = layout.objects.get(object_id).cloned() else {
        return Ok(());
    };
    for old in &points_before.objects {
        if old.parent.as_deref() != Some(object_id) {
            continue;
        }
        let Some(next) = points_after.objects.iter().find(|item| item.id == old.id) else {
            continue;
        };
        if next.parent == old.parent {
            continue;
        }
        let Some((child_ns, child_node_id)) = layout.objects.get(&old.id).cloned() else {
            continue;
        };
        if child_ns != parent_ns {
            continue;
        }
        server
            .delete_reference_if_exists(
                &parent_node_id,
                &ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
                &child_node_id.into(),
                true,
                true,
            )
            .with_context(|| format!("摘除对象 {object_id} 下子对象 {} 的旧父引用失败", old.id))?;
    }
    for old in &points_before.points {
        if old.parent != object_id {
            continue;
        }
        let Some(next) = points_after.points.iter().find(|item| item.id == old.id) else {
            continue;
        };
        if next.parent == old.parent {
            continue;
        }
        let Some(ns) = resolve_node_namespace(
            old.namespace.as_deref(),
            &layout.primary,
            &layout.namespace_uris,
            &layout.ns_list,
        ) else {
            continue;
        };
        if ns != parent_ns {
            continue;
        }
        let child_node_id = ua::NodeId::string(ns, &old.id);
        server
            .delete_reference_if_exists(
                &parent_node_id,
                &ua::NodeId::ns0(UA_NS0ID_HASCOMPONENT),
                &child_node_id.into(),
                true,
                true,
            )
            .with_context(|| format!("摘除对象 {object_id} 下点位 {} 的旧父引用失败", old.id))?;
    }
    Ok(())
}

/// 在线删除单个 Object 节点及其 Description 属性子节点（子点位/方法/View 需先移除）。
pub(crate) fn remove_object_node(
    server: &Server,
    layout: &mut NodeLayout,
    object_id: &str,
) -> Result<()> {
    if let Some((_, node_id)) = layout.objects.remove(object_id) {
        if let Ok((references, _)) = server.browse(
            64,
            &ua::BrowseDescription::default()
                .with_node_id(&node_id)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASPROPERTY))
                .with_include_subtypes(true),
        ) {
            for reference in references {
                let child = reference.node_id().node_id().clone();
                let _ = server.delete_node(&child);
            }
        }
        server
            .delete_node(&node_id)
            .with_context(|| format!("删除 Object {object_id} 的节点失败"))?;
    }
    layout.skipped_objects.remove(object_id);
    Ok(())
}

/// 解析点位引用的 DataType 节点与枚举/结构编码规格；枚举/结构类型未暴露时返回 `None`。
fn resolve_point_data_type(
    layout: &NodeLayout,
    point: &PointConfig,
    ns: u16,
) -> Result<Option<ResolvedPointDataType>> {
    if point.data_type == PointDataType::Enum {
        let enum_name = point
            .enum_type
            .as_deref()
            .with_context(|| format!("枚举点位 {} 缺少 enum_type", point.id))?;
        let Some((enum_ns, enum_node_id, custom_type)) = layout.enum_nodes.get(enum_name) else {
            // 枚举类型所在 ns 未暴露；validator 已给出 warning。
            return Ok(None);
        };
        anyhow::ensure!(
            *enum_ns == ns,
            "Point {} 与枚举类型 {} 的 namespace 不一致",
            point.id,
            enum_name
        );
        Ok(Some((enum_node_id.clone(), Some(*custom_type), None)))
    } else if point.data_type == PointDataType::Structure {
        let struct_name = point
            .struct_type
            .as_deref()
            .with_context(|| format!("结构点位 {} 缺少 struct_type", point.id))?;
        let Some((struct_ns, struct_node_id, spec)) = layout.struct_types.get(struct_name) else {
            // 结构类型所在 ns 未暴露；validator 已给出 warning。
            return Ok(None);
        };
        anyhow::ensure!(
            *struct_ns == ns,
            "Point {} 与结构类型 {} 的 namespace 不一致",
            point.id,
            struct_name
        );
        Ok(Some((struct_node_id.clone(), None, Some(spec.clone()))))
    } else {
        Ok(Some((point_ua_data_type(point.data_type), None, None)))
    }
}

/// 注册单个点位节点（含元数据属性、`Historizing` 与授权登记）。
///
/// 返回 `Ok(None)` 表示该点位在端点未暴露（命名空间或引用的类型未声明），调用方应跳过；
/// 初次构建与增量热更新共用本函数，保证两条路注册的节点形态一致。
#[allow(clippy::too_many_arguments)]
pub(crate) fn register_point_node(
    server: &Server,
    layout: &NodeLayout,
    points: &PointsConfig,
    point: &PointConfig,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
    write_back: Option<&comm_core::WriteBackQueue>,
    history: &HistorySlot,
    authorization: Option<&Authorization>,
) -> Result<Option<(u16, ua::NodeId)>> {
    let Some(ns) = resolve_node_namespace(
        point.namespace.as_deref(),
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    ) else {
        return Ok(None);
    };
    let Some((parent_ns, parent_node_id)) = layout.objects.get(&point.parent) else {
        if layout.skipped_objects.contains(&point.parent) {
            // 父对象所在 ns 未暴露；validator 已给出 warning。
            return Ok(None);
        }
        anyhow::bail!("找不到父对象: {}", point.parent);
    };
    anyhow::ensure!(
        *parent_ns == ns,
        "Point {} 与父对象 {} 的 namespace 不一致",
        point.id,
        point.parent
    );

    // 枚举/结构点位的变量 DataType 指向自定义类型节点；枚举值按 Int32 编码。
    let Some((data_type, enum_type, structure)) = resolve_point_data_type(layout, point, ns)?
    else {
        return Ok(None);
    };

    let access = match point.access {
        PointAccess::ReadOnly => ua::AccessLevelType::NONE.with_current_read(true),
        PointAccess::ReadWrite => ua::AccessLevelType::NONE
            .with_current_read(true)
            .with_current_write(true),
    };

    let display_name = ua::LocalizedText::new("zh-CN", &point.display_name)?;
    let point_node_id = ua::NodeId::string(ns, &point.id);
    let value_rank = point
        .data_type
        .value_rank()
        .expect("结构体已在配置层展开，不会注册为变量节点");

    // 模拟量：数值标量（Double / Int32 / Int64）且配置了 limits 时按 AnalogItemType 建模，
    // limits 同时作为标准 EURange 暴露，客户端据此知道量程而不是只做写入校验。
    let analog = matches!(
        point.data_type,
        PointDataType::Double | PointDataType::Int32 | PointDataType::Int64
    ) && point.limits.is_some();
    let Some(type_definition) = resolve_point_type_node(layout, points, point, ns)? else {
        // 变量类型所在 ns 未暴露（validator 已告警）：点位跳过。
        return Ok(None);
    };

    // ValueRank = 1 时必须给出 1 个 ArrayDimensions（0 表示维度未知），
    // 否则 open62541 在写 ArrayDimensions 属性时返回 BadTypeMismatch。
    let mut attributes = ua::VariableAttributes::default()
        .with_data_type(&data_type)
        .with_access_level(&access)
        .with_display_name(&display_name)
        .with_value_rank(value_rank);

    if value_rank == 1 {
        attributes = attributes.with_array_dimensions(&[0]);
    }

    server
        .add_data_source_variable_node(
            VariableNode {
                requested_new_node_id: Some(point_node_id.clone()),
                parent_node_id: parent_node_id.clone(),
                reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASCOMPONENT),
                browse_name: ua::QualifiedName::new(ns, &point.browse_name),
                type_definition,
                attributes,
            },
            PointDataSource {
                point_id: point.id.clone(),
                node_id: point_node_id.clone(),
                store: point_store.clone(),
                write_stats: write_stats.clone(),
                write_back: write_back.cloned(),
                history: Arc::clone(history),
                enum_type,
                structure,
                freshness: Arc::clone(&layout.freshness),
                default_freshness: policy_for_point(point, layout.global_freshness),
            },
        )
        .with_context(|| format!("注册点位 {} 的变量节点失败", point.id))?;

    // 标记 Historizing，第三方客户端才会认为该节点支持 HistoryRead。
    // 结构点位 v1 不记录历史（值模型/HistoryRead 尚未支持 ExtensionObject 结构）。
    if current_store(history).point_enabled(&point.id)
        && point.data_type != PointDataType::Structure
    {
        server
            .write_historizing(&point_node_id, true)
            .with_context(|| format!("设置点位 {} 的 Historizing 失败", point.id))?;
    }

    // 元数据：Description / EngineeringUnits / PointKind。
    // 直接按配置写标准 Property 子节点，客户端可读、UaExpert 可见。
    add_text_property(
        server,
        ns,
        &point_node_id,
        &point.id,
        crate::PROPERTY_DESCRIPTION,
        point.description.as_deref().unwrap_or(&point.display_name),
    )?;
    add_text_property(
        server,
        ns,
        &point_node_id,
        &point.id,
        crate::PROPERTY_POINT_KIND,
        point.point_kind.label(),
    )?;
    if let Some(io_type) = point.io_type {
        add_text_property(
            server,
            ns,
            &point_node_id,
            &point.id,
            crate::PROPERTY_IO_TYPE,
            io_type.label(),
        )?;
    }
    if let Some(unit) = point.engineering_unit.as_deref() {
        add_eu_information_property(
            server,
            ns,
            &point_node_id,
            &point.id,
            unit,
            point.engineering_unit_id.unwrap_or(0),
        )?;
    }

    // AnalogItemType 的必选组件：范围以 Range 结构暴露，客户端可读下限/上限。
    if analog && let Some(limits) = &point.limits {
        add_range_property(server, ns, &point_node_id, &point.id, limits)?;
    }

    if let Some(authorization) = authorization {
        authorization.register_point(point_node_id.clone(), point);
    }

    Ok(Some((ns, point_node_id)))
}

/// 删除运行时点位节点及其元数据属性；点位未在本端点注册时为空操作。
pub(crate) fn remove_point_node(
    server: &Server,
    layout: &NodeLayout,
    point: &PointConfig,
    authorization: Option<&Authorization>,
) -> Result<()> {
    let Some(ns) = resolve_node_namespace(
        point.namespace.as_deref(),
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    ) else {
        return Ok(());
    };
    if !layout.objects.contains_key(&point.parent) {
        // 父对象未暴露：该点位当初就没注册。
        return Ok(());
    }
    if point.data_type == PointDataType::Enum
        && point
            .enum_type
            .as_deref()
            .is_none_or(|name| !layout.enum_nodes.contains_key(name))
    {
        return Ok(());
    }
    if point.data_type == PointDataType::Structure
        && point
            .struct_type
            .as_deref()
            .is_none_or(|name| !layout.struct_types.contains_key(name))
    {
        return Ok(());
    }

    let node_id = ua::NodeId::string(ns, &point.id);
    for property in [
        crate::PROPERTY_DESCRIPTION,
        crate::PROPERTY_POINT_KIND,
        crate::PROPERTY_IO_TYPE,
        crate::PROPERTY_ENGINEERING_UNITS,
        crate::PROPERTY_EURANGE,
    ] {
        delete_meta_property(server, ns, &point.id, property);
    }
    server
        .delete_node(&node_id)
        .with_context(|| format!("删除点位 {} 的节点失败", point.id))?;
    if let Some(authorization) = authorization {
        authorization.unregister_point(&node_id);
    }
    Ok(())
}

/// 全局 `[history].enabled` 切换时，批量刷新所有已注册点位节点的 `Historizing` 属性。
pub(crate) fn update_all_historizing(
    server: &Server,
    layout: &NodeLayout,
    points: &PointsConfig,
    history_enabled: bool,
) -> Result<()> {
    for point in &points.points {
        if !point_node_registered(layout, points, point) {
            continue;
        }
        let Some(ns) = resolve_node_namespace(
            point.namespace.as_deref(),
            &layout.primary,
            &layout.namespace_uris,
            &layout.ns_list,
        ) else {
            continue;
        };
        let node_id = ua::NodeId::string(ns, &point.id);
        let historizing =
            history_enabled && point.history && point.data_type != PointDataType::Structure;
        server
            .write_historizing(&node_id, historizing)
            .with_context(|| format!("更新点位 {} 的 Historizing 失败", point.id))?;
    }
    Ok(())
}

/// 点位是否会在当前地址空间里注册节点（与 `register_point_node` 的跳过条件一致）。
pub(crate) fn point_node_registered(
    layout: &NodeLayout,
    points: &PointsConfig,
    point: &PointConfig,
) -> bool {
    let Some(ns) = resolve_node_namespace(
        point.namespace.as_deref(),
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    ) else {
        return false;
    };
    let Some((parent_ns, _)) = layout.objects.get(&point.parent) else {
        return false;
    };
    if *parent_ns != ns {
        return false;
    }
    match point.data_type {
        PointDataType::Enum => point
            .enum_type
            .as_deref()
            .and_then(|name| layout.enum_nodes.get(name))
            .is_some_and(|(enum_ns, _, _)| *enum_ns == ns),
        PointDataType::Structure => point
            .struct_type
            .as_deref()
            .and_then(|name| layout.struct_types.get(name))
            .is_some_and(|(struct_ns, _, _)| *struct_ns == ns),
        _ => resolve_point_type_node(layout, points, point, ns)
            .map(|node| node.is_some())
            .unwrap_or(false),
    }
}

/// 解析点位 `type_definition` 对应的变量类型节点；None 表示引用的自定义 VariableType 被跳过。
fn resolve_point_type_node(
    layout: &NodeLayout,
    points: &PointsConfig,
    point: &PointConfig,
    point_ns: u16,
) -> Result<Option<ua::NodeId>> {
    match point.type_definition.as_deref() {
        Some(text) => {
            if let Some(variable_type) = points.variable_type_by_reference(text) {
                let Some((type_ns, type_node_id)) = layout.variable_types.get(&variable_type.id)
                else {
                    // 配置内 VariableType 因命名空间未暴露被跳过：引用它的点位一并跳过。
                    return Ok(None);
                };
                anyhow::ensure!(
                    *type_ns == point_ns,
                    "Point {} 与变量类型 {} 的 namespace 不一致",
                    point.id,
                    variable_type.id
                );
                Ok(Some(type_node_id.clone()))
            } else {
                Ok(Some(text.parse().with_context(|| {
                    format!("Point {} 的 type_definition 无法解析: {text}", point.id)
                })?))
            }
        }
        None => Ok(Some(default_point_type_node(point))),
    }
}

fn default_point_type_node(point: &PointConfig) -> ua::NodeId {
    let analog = matches!(
        point.data_type,
        PointDataType::Double | PointDataType::Int32 | PointDataType::Int64
    ) && point.limits.is_some();
    ua::NodeId::ns0(if analog {
        UA_NS0ID_ANALOGITEMTYPE
    } else {
        UA_NS0ID_BASEDATAVARIABLETYPE
    })
}

/// 旧配置命名空间在当前布局中的索引；旧节点已随新配置迁移时仍用于定位旧 cfg 的 NodeId 来源。
fn old_config_namespace(layout: &NodeLayout, namespace: Option<&str>, fallback_ns: u16) -> u16 {
    resolve_node_namespace(
        namespace,
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    )
    .unwrap_or(fallback_ns)
}

/// 解析旧点位当前实际持有的类型定义引用节点。
///
/// 命名空间迁移先把旧类型节点原地迁到新 NodeId，并重映射所有实例的类型引用；因此布局索引中
/// 仍存在的旧类型优先使用迁移后的 NodeId。类型被删除时退回旧配置的命名空间，供容错删除使用。
fn resolve_old_point_type_node(
    layout: &NodeLayout,
    points_before: &PointsConfig,
    before: &PointConfig,
    fallback_ns: u16,
) -> Result<ua::NodeId> {
    match before.type_definition.as_deref() {
        None => Ok(default_point_type_node(before)),
        Some(text) => {
            if let Some(variable_type) = points_before.variable_type_by_reference(text) {
                if let Some((_, migrated)) = layout.variable_types.get(&variable_type.id) {
                    return Ok(migrated.clone());
                }
                let ns = old_config_namespace(layout, before.namespace.as_deref(), fallback_ns);
                return Ok(ua::NodeId::string(ns, &variable_type.id));
            }
            text.parse::<ua::NodeId>()
                .with_context(|| format!("Point {} 的 type_definition 无法解析: {text}", before.id))
        }
    }
}

/// 解析旧点位当前父引用所在的父对象节点：按旧配置命名空间定位，父对象可能已迁移或删除。
fn resolve_old_point_parent_node(
    layout: &NodeLayout,
    before: &PointConfig,
    fallback_ns: u16,
) -> ua::NodeId {
    let ns = old_config_namespace(layout, before.namespace.as_deref(), fallback_ns);
    ua::NodeId::string(ns, &before.parent)
}

/// 切换点位 DataType、枚举/结构引用或 ValueRank：原地替换数据源回调上下文，按需原位更新
/// ValueRank/ArrayDimensions，再写 DataType 属性；不删除节点，因此已有监控项与订阅保持。
/// 当前值类型或结构布局在预迁移后仍不兼容时返回错误，由上层回退并继续使用旧配置。
#[allow(clippy::too_many_arguments)]
fn update_point_data_type_reference(
    server: &Server,
    layout: &NodeLayout,
    point: &PointConfig,
    ns: u16,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
    write_back: Option<&comm_core::WriteBackQueue>,
    history: &HistorySlot,
    value_rank_change: Option<i32>,
) -> Result<()> {
    let Some((data_type, enum_type, structure)) = resolve_point_data_type(layout, point, ns)?
    else {
        anyhow::bail!("点位 {} 的新枚举/结构类型未注册", point.id);
    };
    let state = point_store
        .get(&point.id)
        .map_err(|error| anyhow::anyhow!("读取点位 {} 当前值失败: {error}", point.id))?;
    match (&structure, &state.value) {
        (Some(spec), PointValue::Structure(value)) => {
            anyhow::ensure!(
                spec.scalars_from_value(value).is_some(),
                "点位 {} 当前结构值与新结构类型布局不兼容，需整代重建",
                point.id
            );
        }
        (Some(_), _) => {
            anyhow::bail!("点位 {} 当前值不是结构体，无法切换结构类型", point.id);
        }
        (None, PointValue::Int32(_)) if point.data_type == PointDataType::Enum => {}
        (None, _) if point.data_type == PointDataType::Enum => {
            anyhow::bail!("点位 {} 当前值不是整数，无法切换枚举类型", point.id);
        }
        _ => {}
    }

    let node_id = ua::NodeId::string(ns, &point.id);
    server
        .set_data_source(
            &node_id,
            PointDataSource {
                point_id: point.id.clone(),
                node_id: node_id.clone(),
                store: point_store.clone(),
                write_stats: Arc::clone(write_stats),
                write_back: write_back.cloned(),
                history: Arc::clone(history),
                enum_type,
                structure,
                freshness: Arc::clone(&layout.freshness),
                default_freshness: policy_for_point(point, layout.global_freshness),
            },
        )
        .with_context(|| format!("替换点位 {} 的数据源失败", point.id))?;
    if let Some(value_rank) = value_rank_change {
        // 先换数据源再更新形状：后续 write_data_type 会按新 ValueRank/ArrayDimensions 校验当前值。
        let array_dimensions: &[u32] = if value_rank == 1 { &[0] } else { &[] };
        server
            .replace_variable_value_rank(&node_id, value_rank, array_dimensions)
            .with_context(|| format!("更新点位 {} 的 ValueRank/ArrayDimensions 失败", point.id))?;
    }
    server
        .write_data_type(&node_id, &data_type)
        .with_context(|| format!("更新点位 {} 的 DataType 属性失败", point.id))?;
    Ok(())
}

/// 在线更新点位元数据：`DisplayName` 属性、元数据属性子节点、`Historizing`、父引用、类型引用与角色授权。
///
/// 只用于增量热更新允许的字段（`display_name`/`description`/`point_kind`/`io_type`/
/// `engineering_unit`/`limits` 数值变化、数据类型标量切换与历史开关变化）；点位节点本身与订阅保留。
#[allow(clippy::too_many_arguments)]
pub(crate) fn update_point_metadata(
    server: &Server,
    layout: &NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    before: &PointConfig,
    after: &PointConfig,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
    write_back: Option<&comm_core::WriteBackQueue>,
    history: &HistorySlot,
    authorization: Option<&Authorization>,
) -> Result<()> {
    let Some(ns) = resolve_node_namespace(
        after.namespace.as_deref(),
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    ) else {
        return Ok(());
    };
    let after_registered = point_node_registered(layout, points_after, after);
    // 命名空间迁移或旧枚举/结构/类型定义节点被同 ID 新类别节点替换后，layout 已按新配置
    // 变化，无法再用旧配置完整判定原节点是否注册；以调用方（曝光计划 active_points）筛选
    // 为准，只要新配置可注册就按已存在节点更新。
    let before_registered = point_node_registered(layout, points_after, before) || after_registered;
    if !after_registered {
        if before_registered {
            anyhow::bail!("点位 {} 更新后将被跳过，需整代重建", after.id);
        }
        return Ok(());
    }
    let node_id = ua::NodeId::string(ns, &after.id);

    if before.browse_name != after.browse_name {
        rename_node_browse_name(
            server,
            &node_id,
            &ua::QualifiedName::new(ns, &after.browse_name),
        )?;
    }

    if before.display_name != after.display_name {
        let display_name = ua::LocalizedText::new("zh-CN", &after.display_name)?;
        server
            .write_display_name(&node_id, &display_name)
            .with_context(|| format!("更新点位 {} 的 DisplayName 失败", after.id))?;
    }

    let old_description = before
        .description
        .as_deref()
        .unwrap_or(&before.display_name);
    let new_description = after.description.as_deref().unwrap_or(&after.display_name);
    if old_description != new_description {
        delete_meta_property(server, ns, &after.id, crate::PROPERTY_DESCRIPTION);
        add_text_property(
            server,
            ns,
            &node_id,
            &after.id,
            crate::PROPERTY_DESCRIPTION,
            new_description,
        )?;
    }

    if before.point_kind != after.point_kind {
        delete_meta_property(server, ns, &after.id, crate::PROPERTY_POINT_KIND);
        add_text_property(
            server,
            ns,
            &node_id,
            &after.id,
            crate::PROPERTY_POINT_KIND,
            after.point_kind.label(),
        )?;
    }

    if before.io_type != after.io_type {
        delete_meta_property(server, ns, &after.id, crate::PROPERTY_IO_TYPE);
        if let Some(io_type) = after.io_type {
            add_text_property(
                server,
                ns,
                &node_id,
                &after.id,
                crate::PROPERTY_IO_TYPE,
                io_type.label(),
            )?;
        }
    }

    if before.engineering_unit != after.engineering_unit
        || before.engineering_unit_id != after.engineering_unit_id
    {
        delete_meta_property(server, ns, &after.id, crate::PROPERTY_ENGINEERING_UNITS);
        if let Some(unit) = after.engineering_unit.as_deref() {
            add_eu_information_property(
                server,
                ns,
                &node_id,
                &after.id,
                unit,
                after.engineering_unit_id.unwrap_or(0),
            )?;
        }
    }

    if before.limits != after.limits {
        delete_meta_property(server, ns, &after.id, crate::PROPERTY_EURANGE);
        if let Some(limits) = &after.limits {
            add_range_property(server, ns, &node_id, &after.id, limits)?;
        }
    }

    if before.access != after.access {
        let access = match after.access {
            PointAccess::ReadOnly => ua::AccessLevelType::NONE.with_current_read(true),
            PointAccess::ReadWrite => ua::AccessLevelType::NONE
                .with_current_read(true)
                .with_current_write(true),
        };
        server
            .write_access_level(&node_id, &access)
            .with_context(|| format!("更新点位 {} 的 AccessLevel 失败", after.id))?;
    }

    if before.history != after.history || before.data_type != after.data_type {
        let historizing = points_after.history.enabled
            && after.history
            && after.data_type != PointDataType::Structure;
        server
            .write_historizing(&node_id, historizing)
            .with_context(|| format!("更新点位 {} 的 Historizing 失败", after.id))?;
    }

    if before.parent != after.parent {
        let old_parent_node = resolve_old_point_parent_node(layout, before, ns);
        let (new_parent_ns, new_parent_node) = layout
            .objects
            .get(&after.parent)
            .with_context(|| format!("找不到点位 {} 的新父对象 {}", after.id, after.parent))?;
        anyhow::ensure!(*new_parent_ns == ns, "新父对象与点位的 namespace 不一致");
        server
            .delete_reference_if_exists(
                &old_parent_node,
                &ua::NodeId::ns0(UA_NS0ID_HASCOMPONENT),
                &node_id.clone().into(),
                true,
                true,
            )
            .with_context(|| format!("移除点位 {} 的旧父引用失败", after.id))?;
        server
            .add_reference(
                new_parent_node,
                &ua::NodeId::ns0(UA_NS0ID_HASCOMPONENT),
                &node_id.clone().into(),
                true,
            )
            .with_context(|| format!("添加点位 {} 的新父引用失败", after.id))?;
    }

    // 实际类型定义可能随显式 type_definition 或 limits 有无（默认 AnalogItemType/BaseDataVariableType）变化。
    let old_type = resolve_old_point_type_node(layout, points_before, before, ns)
        .with_context(|| format!("点位 {} 的旧类型定义未注册", after.id))?;
    let new_type = resolve_point_type_node(layout, points_after, after, ns)?
        .with_context(|| format!("点位 {} 的新类型定义未注册或已跳过", after.id))?;
    if old_type != new_type {
        if before.type_definition != after.type_definition {
            let old_members =
                collect_variable_type_members(points_before, before.type_definition.as_deref());
            let new_members =
                collect_variable_type_members(points_after, after.type_definition.as_deref());
            replace_type_members(
                server,
                ns,
                &node_id,
                &after.id,
                &old_members,
                &new_members,
                &layout_member_resolver(layout),
            )?;
        }
        server
            .delete_reference_if_exists(
                &node_id,
                &ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION),
                &old_type.into(),
                true,
                true,
            )
            .with_context(|| format!("移除点位 {} 的旧类型定义引用失败", after.id))?;
        server
            .add_reference(
                &node_id,
                &ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION),
                &new_type.into(),
                true,
            )
            .with_context(|| format!("添加点位 {} 的新类型定义引用失败", after.id))?;
    }

    // 类型定义引用更新后再写 DataType：open62541 会按当前 TypeDefinition 约束校验新 DataType。
    if before.data_type != after.data_type
        || before.enum_type != after.enum_type
        || before.struct_type != after.struct_type
    {
        let value_rank_change = (before.data_type.value_rank() != after.data_type.value_rank())
            .then(|| {
                after
                    .data_type
                    .value_rank()
                    .expect("结构体已在配置层展开，不会注册为变量节点")
            });
        update_point_data_type_reference(
            server,
            layout,
            after,
            ns,
            point_store,
            write_stats,
            write_back,
            history,
            value_rank_change,
        )?;
    }

    if (before.read_roles != after.read_roles || before.write_roles != after.write_roles)
        && let Some(authorization) = authorization
    {
        authorization.unregister_point(&node_id);
        authorization.register_point(node_id, after);
    }
    Ok(())
}

/// 结构字段变化后刷新仍引用该结构类型的已有点位数据源，使其按新布局编码读取。
#[allow(clippy::too_many_arguments)]
pub(crate) fn refresh_structure_point_data_sources(
    server: &Server,
    layout: &NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
    write_back: Option<&comm_core::WriteBackQueue>,
    history: &HistorySlot,
    changed_structs: &HashSet<String>,
) -> Result<()> {
    for point in &points_after.points {
        if point.data_type != PointDataType::Structure {
            continue;
        }
        let Some(before) = points_before.points.iter().find(|old| old.id == point.id) else {
            continue;
        };
        if before.data_type != PointDataType::Structure || before.struct_type != point.struct_type {
            continue;
        }
        let Some(struct_type) = point.struct_type.as_deref() else {
            continue;
        };
        if !changed_structs.contains(struct_type) {
            continue;
        }
        if !point_node_registered(layout, points_before, before) {
            continue;
        }
        let Some(ns) = resolve_node_namespace(
            point.namespace.as_deref(),
            &layout.primary,
            &layout.namespace_uris,
            &layout.ns_list,
        ) else {
            continue;
        };
        update_point_data_type_reference(
            server,
            layout,
            point,
            ns,
            point_store,
            write_stats,
            write_back,
            history,
            None,
        )
        .with_context(|| format!("刷新结构点位 {} 的数据源失败", point.id))?;
    }
    Ok(())
}

/// 浏览节点下全部聚合子节点，按 BrowseName 建索引（类型成员同步/刷新共用）。
fn aggregate_children_by_name(
    server: &Server,
    parent_node_id: &ua::NodeId,
) -> Result<HashMap<String, ua::NodeId>> {
    let (references, _) = server
        .browse(
            64,
            &ua::BrowseDescription::default()
                .with_node_id(parent_node_id)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_AGGREGATES))
                .with_include_subtypes(true),
        )
        .context("浏览聚合子节点失败")?;
    let mut children = HashMap::new();
    for reference in references {
        if let Some(name) = reference.browse_name().name().as_str() {
            children
                .entry(name.to_owned())
                .or_insert_with(|| reference.node_id().node_id().clone());
        }
    }
    Ok(children)
}

/// 结构字段变化后迁移已存在的类型成员声明与实例成员节点保存的值：旧布局字段保留，新字段按
/// 成员新初始值补齐，并按新版自定义 `UA_DataType` 重写 Variant；已使用新类型的节点（新注册
/// 或因成员配置变化重建的节点）自动跳过。
#[allow(clippy::too_many_arguments)]
fn refresh_structure_members_on_node(
    server: &Server,
    owner_node_id: &ua::NodeId,
    owner_label: &str,
    members: &[comm_points::TypeMemberConfig],
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    old_struct_specs: &HashMap<String, StructureSpec>,
    new_struct_specs: &HashMap<String, StructureSpec>,
) -> Result<()> {
    let structured_members: Vec<&comm_points::TypeMemberConfig> = members
        .iter()
        .filter(|member| {
            member.data_type == PointDataType::Structure
                && member
                    .struct_type
                    .as_deref()
                    .is_some_and(|id| old_struct_specs.contains_key(id))
        })
        .collect();
    if structured_members.is_empty() {
        return Ok(());
    }
    let children = aggregate_children_by_name(server, owner_node_id)
        .with_context(|| format!("浏览 {owner_label} 的成员节点失败"))?;
    for member in structured_members {
        let Some(struct_id) = member.struct_type.as_deref() else {
            continue;
        };
        let Some(old_spec) = old_struct_specs.get(struct_id) else {
            continue;
        };
        let Some(new_spec) = new_struct_specs.get(struct_id) else {
            continue;
        };
        let Some(child_node_id) = children.get(&member.browse_name) else {
            continue;
        };
        let Ok(variant) = server.read_value(child_node_id) else {
            // 未配置 initial_value 的成员节点没有值，保持无值状态。
            continue;
        };
        if new_spec
            .data_type
            .read_structure(&variant, &new_spec.kinds)
            .is_some()
        {
            continue;
        }
        let Some(old_scalars) = old_spec.data_type.read_structure(&variant, &old_spec.kinds) else {
            continue;
        };
        let Some(old_value) = old_spec.value_from_scalars(&old_scalars) else {
            continue;
        };
        let old_config = points_before
            .struct_types
            .iter()
            .find(|item| item.id == struct_id)
            .with_context(|| format!("找不到结构类型 {struct_id} 的旧定义"))?;
        let new_config = points_after
            .struct_types
            .iter()
            .find(|item| item.id == struct_id)
            .with_context(|| format!("找不到结构类型 {struct_id} 的新定义"))?;
        let default =
            member_structure_default(member, &points_after.enums, &points_after.struct_types)?
                .with_context(|| format!("结构成员 {} 缺少默认结构值", member.browse_name))?;
        let migrated =
            migrate_structure_value(&old_config.fields, &new_config.fields, &old_value, &default);
        let scalars = new_spec.scalars_from_value(&migrated).with_context(|| {
            format!(
                "结构成员 {} 迁移后的值无法按新结构类型 {struct_id} 编码",
                member.browse_name
            )
        })?;
        let new_variant = new_spec
            .data_type
            .structure_variant(&new_spec.kinds, &scalars)
            .map_err(|_| {
                anyhow::anyhow!(
                    "结构成员 {} 迁移后的值无法构造结构 Variant",
                    member.browse_name
                )
            })?;
        if server.write_value(child_node_id, &new_variant).is_err() {
            // 自定义结构 NodeId 迁移后节点 DataType 属性仍指向旧节点，先直写内部值，
            // 再由 refresh_custom_type_member_data_types 更新 DataType 属性。
            server
                .set_internal_value_unchecked(child_node_id, &new_variant)
                .with_context(|| {
                    format!(
                        "更新 {owner_label} 成员 {} 的结构值失败",
                        member.browse_name
                    )
                })?;
        }
    }
    Ok(())
}

/// 结构字段变化后刷新全部已有类型成员声明（ObjectType/VariableType）与实例成员（对象/点位）
/// 节点中保存的结构值。
pub(crate) fn refresh_structure_member_values(
    server: &Server,
    layout: &NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    old_struct_specs: &HashMap<String, StructureSpec>,
) -> Result<()> {
    let mut new_struct_specs = HashMap::with_capacity(old_struct_specs.len());
    for struct_id in old_struct_specs.keys() {
        if let Some((_, _, spec)) = layout.struct_types.get(struct_id) {
            new_struct_specs.insert(struct_id.clone(), spec.clone());
        }
    }
    for object_type in &points_after.object_types {
        let Some((_, node_id)) = layout.object_types.get(&object_type.id) else {
            continue;
        };
        refresh_structure_members_on_node(
            server,
            node_id,
            &format!("ObjectType {}", object_type.id),
            &object_type.members,
            points_before,
            points_after,
            old_struct_specs,
            &new_struct_specs,
        )?;
    }
    for variable_type in &points_after.variable_types {
        let Some((_, node_id)) = layout.variable_types.get(&variable_type.id) else {
            continue;
        };
        refresh_structure_members_on_node(
            server,
            node_id,
            &format!("VariableType {}", variable_type.id),
            &variable_type.members,
            points_before,
            points_after,
            old_struct_specs,
            &new_struct_specs,
        )?;
    }
    for object in &points_after.objects {
        let Some((_, node_id)) = layout.objects.get(&object.id) else {
            continue;
        };
        let members = collect_object_type_members(points_after, object.type_definition.as_deref());
        refresh_structure_members_on_node(
            server,
            node_id,
            &format!("Object {}", object.id),
            &members,
            points_before,
            points_after,
            old_struct_specs,
            &new_struct_specs,
        )?;
    }
    for point in &points_after.points {
        if !point_node_registered(layout, points_after, point) {
            continue;
        }
        let members = collect_variable_type_members(points_after, point.type_definition.as_deref());
        if members.is_empty() {
            continue;
        }
        let Some(ns) = resolve_node_namespace(
            point.namespace.as_deref(),
            &layout.primary,
            &layout.namespace_uris,
            &layout.ns_list,
        ) else {
            continue;
        };
        let node_id = ua::NodeId::string(ns, &point.id);
        refresh_structure_members_on_node(
            server,
            &node_id,
            &format!("Point {}", point.id),
            &members,
            points_before,
            points_after,
            old_struct_specs,
            &new_struct_specs,
        )?;
    }
    Ok(())
}

/// 解析 View 引用的目标节点（对象或点位）；未注册/被跳过时返回 None。
fn view_target_node(
    layout: &NodeLayout,
    points: &PointsConfig,
    target: &str,
) -> Option<(u16, ua::NodeId)> {
    if let Some(node) = layout.objects.get(target) {
        return Some(node.clone());
    }
    let point = points.points.iter().find(|item| item.id == target)?;
    if !layout.objects.contains_key(&point.parent) {
        return None;
    }
    if point.data_type == PointDataType::Enum
        && point
            .enum_type
            .as_deref()
            .is_none_or(|name| !layout.enum_nodes.contains_key(name))
    {
        return None;
    }
    if point.data_type == PointDataType::Structure
        && point
            .struct_type
            .as_deref()
            .is_none_or(|name| !layout.struct_types.contains_key(name))
    {
        return None;
    }
    let ns = resolve_node_namespace(
        point.namespace.as_deref(),
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    )?;
    Some((ns, ua::NodeId::string(ns, &point.id)))
}

/// 在线注册单个 View 节点及其 Organizes 引用与 Description 属性（增量热更新使用）。
pub(crate) fn register_view_node(
    server: &Server,
    layout: &NodeLayout,
    view: &ViewConfig,
    points: &PointsConfig,
) -> Result<()> {
    let Some(ns) = resolve_node_namespace(
        view.namespace.as_deref(),
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    ) else {
        return Ok(());
    };
    let targets = view
        .nodes
        .iter()
        .filter_map(|target| view_target_node(layout, points, target).map(|node| (target, node)))
        .collect::<Vec<_>>();
    if targets.is_empty() {
        return Ok(());
    }
    for (target, (target_ns, _)) in &targets {
        anyhow::ensure!(
            *target_ns == ns,
            "View {} 与目标节点 {} 的 namespace 不一致（{} != {}）",
            view.id,
            target,
            target_ns,
            ns
        );
    }

    let view_node_id = ua::NodeId::string(ns, &view.id);
    let display_name = ua::LocalizedText::new("zh-CN", &view.display_name)?;
    let attributes = ua::ViewAttributes::default().with_display_name(&display_name);
    let node = Node::new(
        ua::NodeId::ns0(UA_NS0ID_VIEWSFOLDER),
        ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
        ua::QualifiedName::new(ns, view.browse_name()),
        attributes,
    )
    .with_requested_new_node_id(view_node_id.clone());

    let added = server
        .add_node(node)
        .with_context(|| format!("注册 View {} 失败", view.id))?;
    for (target, (_, target_node)) in &targets {
        server
            .add_reference(
                &added,
                &ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
                &target_node.clone().into(),
                true,
            )
            .with_context(|| format!("View {} 添加引用 {} 失败", view.id, target))?;
    }
    if let Some(description) = view.description.as_deref() {
        add_text_property(
            server,
            ns,
            &view_node_id,
            &view.id,
            "Description",
            description,
        )?;
    }
    Ok(())
}

/// 目标对象/点位以同 ID 重建后，为仍存活的 View 补回丢失的 `Organizes` 目标引用。
///
/// open62541 删除旧目标节点会一并移除 View 指向它的反向引用；View 配置未变时不会重新注册，
/// 需在节点重建完成后按新布局补回引用。未暴露/已删除的 View 节点不存在，浏览失败时直接跳过。
pub(crate) fn resync_recreated_view_targets(
    server: &Server,
    layout: &NodeLayout,
    points: &PointsConfig,
    recreated_targets: &HashSet<&str>,
) -> Result<()> {
    if recreated_targets.is_empty() {
        return Ok(());
    }
    for view in &points.views {
        if !view
            .nodes
            .iter()
            .any(|target| recreated_targets.contains(target.as_str()))
        {
            continue;
        }
        let Some(ns) = resolve_node_namespace(
            view.namespace.as_deref(),
            &layout.primary,
            &layout.namespace_uris,
            &layout.ns_list,
        ) else {
            continue;
        };
        let view_node_id = ua::NodeId::string(ns, &view.id);
        let Ok((existing, _)) = server.browse(
            4096,
            &ua::BrowseDescription::default()
                .with_node_id(&view_node_id)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_ORGANIZES))
                .with_include_subtypes(true),
        ) else {
            continue;
        };
        let existing_targets: HashSet<ua::NodeId> = existing
            .iter()
            .map(|reference| reference.node_id().node_id().clone())
            .collect();
        for target in &view.nodes {
            if !recreated_targets.contains(target.as_str()) {
                continue;
            }
            let Some((target_ns, target_node)) = view_target_node(layout, points, target) else {
                continue;
            };
            if target_ns != ns || existing_targets.contains(&target_node) {
                continue;
            }
            server
                .add_reference(
                    &view_node_id,
                    &ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
                    &target_node.into(),
                    true,
                )
                .with_context(|| format!("恢复 View {} 对重建目标 {target} 的引用失败", view.id))?;
        }
    }
    Ok(())
}

/// 在线删除单个 View 节点：只删除它的属性子节点和 View 节点本身，目标节点不受影响。
pub(crate) fn remove_view_node(
    server: &Server,
    layout: &NodeLayout,
    view: &ViewConfig,
) -> Result<()> {
    let Some(ns) = resolve_node_namespace(
        view.namespace.as_deref(),
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    ) else {
        return Ok(());
    };
    let node_id = ua::NodeId::string(ns, &view.id);
    // 只按 HasProperty 找子节点：View 的 Organizes 引用指向目标节点，不能误删。
    if let Ok((references, _)) = server.browse(
        64,
        &ua::BrowseDescription::default()
            .with_node_id(&node_id)
            .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASPROPERTY))
            .with_include_subtypes(true),
    ) {
        for reference in references {
            let child = reference.node_id().node_id().clone();
            let _ = server.delete_node(&child);
        }
    }
    let deleted = server.delete_node_if_exists(&node_id);
    deleted.with_context(|| format!("删除 View {} 的节点失败", view.id))
}

/// 删除元数据属性子节点；未配置对应字段时节点本来就不存在，忽略删除失败。
fn delete_meta_property(server: &Server, ns: u16, owner_id: &str, property: &str) {
    let meta = ua::NodeId::string(ns, &format!("{owner_id}.__meta.{property}"));
    let _ = server.delete_node(&meta);
}

/// 把节点的 `namespace`（URI）解析成该端点 NamespaceArray 的索引。
/// 返回 None 表示该 URI 未在端点声明，调用方应跳过该节点并记录 warning。
fn resolve_node_namespace(
    namespace: Option<&str>,
    primary: &str,
    namespace_uris: &[String],
    ns_list: &[u16],
) -> Option<u16> {
    let uri = namespace.unwrap_or(primary);
    namespace_uris
        .iter()
        .position(|candidate| candidate == uri)
        .map(|index| ns_list[index])
}

fn add_enum_data_type_node(
    server: &Server,
    ns: u16,
    enum_config: &EnumConfig,
) -> Result<ua::NodeId> {
    let node_id = ua::NodeId::string(ns, &enum_config.id);
    let display_name = ua::LocalizedText::new("zh-CN", &enum_config.display_name)?;
    let attributes = ua::DataTypeAttributes::default()
        .with_display_name(&display_name)
        .with_description(&ua::LocalizedText::new(
            "zh-CN",
            enum_config.description.as_deref().unwrap_or_default(),
        )?);
    server
        .add_data_type_node(DataTypeNode {
            requested_new_node_id: Some(node_id.clone()),
            parent_node_id: ua::NodeId::ns0(UA_NS0ID_ENUMERATION),
            reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
            browse_name: ua::QualifiedName::new(ns, enum_config.browse_name()),
            attributes,
        })
        .with_context(|| format!("注册枚举类型 {} 失败", enum_config.id))?;
    Ok(node_id)
}

fn sorted_enum_variants(enum_config: &EnumConfig) -> Vec<&comm_points::EnumVariantConfig> {
    let mut ordered: Vec<&comm_points::EnumVariantConfig> = enum_config.variants.iter().collect();
    ordered.sort_by_key(|variant| variant.value);
    ordered
}

fn add_enum_properties(
    server: &Server,
    ns: u16,
    node_id: &ua::NodeId,
    enum_config: &EnumConfig,
    ordered: &[&comm_points::EnumVariantConfig],
) -> Result<()> {
    add_enum_values_property(server, ns, node_id, &enum_config.id, ordered)?;
    if enum_values_are_contiguous(ordered) {
        add_enum_strings_property(server, ns, node_id, &enum_config.id, ordered)?;
    }
    Ok(())
}

/// 构造枚举类型描述（节点 NodeId、BrowseName 与按值排序的变体字段）。
fn enum_type_description(
    ns: u16,
    node_id: &ua::NodeId,
    enum_config: &EnumConfig,
) -> Result<ua::EnumDescription> {
    let ordered = sorted_enum_variants(enum_config);
    let fields = ordered
        .iter()
        .map(|variant| {
            let label = variant.display_name.as_deref().unwrap_or(&variant.name);
            ua::EnumField::new(&variant.name, variant.value, label, label)
                .with_context(|| format!("构造枚举 {} 的字段失败", enum_config.id))
        })
        .collect::<Result<Vec<_>>>()?;
    let definition = ua::EnumDefinition::new(ua::Array::from_slice(&fields));
    Ok(ua::EnumDescription::new_enumeration(
        node_id.clone(),
        ua::QualifiedName::new(ns, enum_config.browse_name()),
        definition,
    ))
}

/// 在线注册枚举类型节点、EnumValues/EnumStrings 与自定义 UA_DataType。
pub(crate) fn register_enum_node(
    server: &Server,
    layout: &mut NodeLayout,
    enum_config: &EnumConfig,
) -> Result<()> {
    let Some(ns) = resolve_node_namespace(
        enum_config.namespace.as_deref(),
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    ) else {
        return Ok(());
    };
    let node_id = add_enum_data_type_node(server, ns, enum_config)?;
    let ordered = sorted_enum_variants(enum_config);
    let description = enum_type_description(ns, &node_id, enum_config)?;
    let custom_type = server
        .register_data_type_description(&node_id, &ua::ExtensionObject::new(&description))
        .with_context(|| format!("注册枚举类型 {} 的自定义类型失败", enum_config.id))?;
    add_enum_properties(server, ns, &node_id, enum_config, &ordered)?;
    layout
        .enum_nodes
        .insert(enum_config.id.clone(), (ns, node_id, custom_type));
    layout
        .enum_configs
        .insert(enum_config.id.clone(), enum_config.clone());
    Ok(())
}

/// 在线更新枚举类型：BrowseName 变化通过重建同 NodeId 节点完成；变体变化时原地替换
/// 自定义 `UA_DataType` 并刷新 EnumValues/EnumStrings，已有实例与订阅保持；其余元数据直接
/// 写 DisplayName/Description。
pub(crate) fn update_enum_node(
    server: &Server,
    layout: &mut NodeLayout,
    before: &EnumConfig,
    after: &EnumConfig,
) -> Result<()> {
    let Some((ns, node_id, _)) = layout.enum_nodes.get(&after.id).cloned() else {
        return Ok(());
    };
    let browse_changed = before.browse_name() != after.browse_name();
    let variants_changed = before.variants != after.variants;
    if browse_changed {
        let detached = detach_type_node_refs(server, &node_id)?;
        delete_has_property_children(server, &node_id);
        server
            .delete_node(&node_id)
            .with_context(|| format!("重建枚举 {} 前删除旧节点失败", after.id))?;
        add_enum_data_type_node(server, ns, after)?;
        let description = enum_type_description(ns, &node_id, after)?;
        server
            .replace_data_type_from_description(&node_id, &ua::ExtensionObject::new(&description))
            .with_context(|| format!("更新枚举 {} 的自定义类型失败", after.id))?;
        let ordered = sorted_enum_variants(after);
        add_enum_properties(server, ns, &node_id, after, &ordered)?;
        restore_type_node_refs(server, &node_id, &detached)?;
    } else if variants_changed {
        delete_has_property_children(server, &node_id);
        let description = enum_type_description(ns, &node_id, after)?;
        server
            .replace_data_type_from_description(&node_id, &ua::ExtensionObject::new(&description))
            .with_context(|| format!("更新枚举 {} 的自定义类型失败", after.id))?;
        let ordered = sorted_enum_variants(after);
        add_enum_properties(server, ns, &node_id, after, &ordered)?;
        update_type_metadata(
            server,
            &node_id,
            &after.id,
            (&before.display_name, before.description.as_deref()),
            (&after.display_name, after.description.as_deref()),
        )?;
    } else {
        update_type_metadata(
            server,
            &node_id,
            &after.id,
            (&before.display_name, before.description.as_deref()),
            (&after.display_name, after.description.as_deref()),
        )?;
    }
    layout.enum_configs.insert(after.id.clone(), after.clone());
    Ok(())
}

/// 在线删除枚举类型节点及其 EnumValues/EnumStrings 属性节点。
pub(crate) fn remove_enum_node(server: &Server, layout: &mut NodeLayout, id: &str) -> Result<()> {
    layout.enum_configs.remove(id);
    if let Some((_, node_id, _)) = layout.enum_nodes.remove(id) {
        detach_type_node_refs(server, &node_id)?;
        delete_has_property_children(server, &node_id);
        server
            .delete_node(&node_id)
            .with_context(|| format!("删除枚举类型 {id} 的节点失败"))?;
    }
    Ok(())
}

fn struct_super_node(
    layout: &NodeLayout,
    points: &PointsConfig,
    ns: u16,
    super_type: Option<&str>,
    owner_id: &str,
) -> Result<ua::NodeId> {
    match super_type {
        None => Ok(ua::NodeId::ns0(UA_NS0ID_STRUCTURE)),
        Some(text) => {
            if let Some(parent) = points.struct_type_by_reference(text) {
                let (super_ns, super_node, _) =
                    layout.struct_types.get(&parent.id).with_context(|| {
                        format!("StructType {owner_id} 的父类型 {} 未注册", parent.id)
                    })?;
                anyhow::ensure!(
                    *super_ns == ns,
                    "StructType {owner_id} 与父类型 {} 的 namespace 不一致",
                    parent.id
                );
                Ok(super_node.clone())
            } else {
                text.parse::<ua::NodeId>().with_context(|| {
                    format!("StructType {owner_id} 的 super_type 无法解析: {text}")
                })
            }
        }
    }
}

/// 注册结构类型节点本体与默认二进制编码节点，返回 `(类型节点, 编码节点)`。
fn add_struct_data_type_node(
    server: &Server,
    ns: u16,
    super_type: ua::NodeId,
    struct_type: &StructTypeConfig,
) -> Result<(ua::NodeId, ua::NodeId)> {
    let node_id = ua::NodeId::string(ns, &struct_type.id);
    let display_name = ua::LocalizedText::new("zh-CN", &struct_type.display_name)?;
    let mut attributes = ua::DataTypeAttributes::default().with_display_name(&display_name);
    if let Some(description) = struct_type.description.as_deref() {
        attributes = attributes.with_description(&ua::LocalizedText::new("zh-CN", description)?);
    }
    server
        .add_data_type_node(DataTypeNode {
            requested_new_node_id: Some(node_id.clone()),
            parent_node_id: super_type,
            reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
            browse_name: ua::QualifiedName::new(ns, struct_type.browse_name()),
            attributes,
        })
        .with_context(|| format!("注册结构类型 {} 失败", struct_type.id))?;
    let encoding_id = format!("{}__Encoding_DefaultBinary", struct_type.id);
    let encoding_node_id = ua::NodeId::string(ns, &encoding_id);
    let encoding_display = ua::LocalizedText::new("zh-CN", "Default Binary")?;
    server
        .add_object_node(ObjectNode {
            requested_new_node_id: Some(encoding_node_id.clone()),
            parent_node_id: ua::NodeId::null(),
            reference_type_id: ua::NodeId::null(),
            browse_name: ua::QualifiedName::new(0, "Default Binary"),
            type_definition: ua::NodeId::ns0(UA_NS0ID_DATATYPEENCODINGTYPE),
            attributes: ua::ObjectAttributes::default().with_display_name(&encoding_display),
        })
        .with_context(|| format!("注册结构类型 {} 的编码节点失败", struct_type.id))?;
    server
        .add_reference(
            &node_id,
            &ua::NodeId::ns0(UA_NS0ID_HASENCODING),
            &ua::ExpandedNodeId::from(encoding_node_id.clone()),
            true,
        )
        .with_context(|| format!("关联结构类型 {} 的编码节点失败", struct_type.id))?;
    Ok((node_id, encoding_node_id))
}

/// 按结构类型配置构造 StructureDescription 与运行时布局信息（字段顺序与标量类型）。
fn struct_type_description(
    ns: u16,
    struct_type_id: &str,
    node_id: &ua::NodeId,
    encoding_node_id: &ua::NodeId,
    struct_type: &StructTypeConfig,
    enum_nodes: &EnumNodeIndex,
) -> Result<(
    ua::StructureDescription,
    Vec<String>,
    Vec<open62541::StructureScalarKind>,
)> {
    let mut field_nodes = Vec::with_capacity(struct_type.fields.len());
    let mut names = Vec::with_capacity(struct_type.fields.len());
    let mut kinds = Vec::with_capacity(struct_type.fields.len());
    for field in &struct_type.fields {
        let (kind, data_type_node) = struct_field_ua_type(ns, struct_type_id, field, enum_nodes)?;
        let description = field.description.as_deref().unwrap_or(&field.name);
        field_nodes.push(
            ua::StructureField::new(&field.name, &data_type_node, description)
                .with_context(|| format!("构造结构字段 {} 失败", field.name))?,
        );
        names.push(field.name.clone());
        kinds.push(kind);
    }
    let definition = ua::StructureDefinition::new(
        ua::Array::from_slice(&field_nodes),
        encoding_node_id.clone(),
        ua::NodeId::ns0(UA_NS0ID_STRUCTURE),
    );
    let description = ua::StructureDescription::new_structure(
        node_id.clone(),
        ua::QualifiedName::new(ns, struct_type.browse_name()),
        definition,
    );
    Ok((description, names, kinds))
}

/// 注册结构类型节点、编码节点与自定义 UA_DataType，返回节点 ID 与运行时布局。
fn add_struct_type_registered(
    server: &Server,
    ns: u16,
    super_type: ua::NodeId,
    struct_type: &StructTypeConfig,
    enum_nodes: &EnumNodeIndex,
) -> Result<(ua::NodeId, StructureSpec)> {
    let (node_id, encoding_node_id) =
        add_struct_data_type_node(server, ns, super_type, struct_type)?;
    let (description, names, kinds) = struct_type_description(
        ns,
        &struct_type.id,
        &node_id,
        &encoding_node_id,
        struct_type,
        enum_nodes,
    )?;
    let custom_type = server
        .register_data_type_description(&node_id, &ua::ExtensionObject::new(&description))
        .with_context(|| format!("注册结构类型 {} 的自定义类型失败", struct_type.id))?;
    Ok((
        node_id,
        StructureSpec {
            data_type: custom_type,
            names,
            kinds,
        },
    ))
}

/// 在线补注册新增的 StructType（支持配置内父子依赖分层）。
pub(crate) fn register_struct_types(
    server: &Server,
    layout: &mut NodeLayout,
    all_points: &PointsConfig,
    added: &[StructTypeConfig],
) -> Result<()> {
    let mut skipped: HashSet<String> = all_points
        .struct_types
        .iter()
        .filter(|item| {
            !layout.struct_types.contains_key(&item.id)
                && !added.iter().any(|new_item| new_item.id == item.id)
        })
        .map(|item| item.id.clone())
        .collect();
    let mut pending: Vec<&StructTypeConfig> = added
        .iter()
        .filter(|item| !layout.struct_types.contains_key(&item.id))
        .collect();
    while !pending.is_empty() {
        let before = pending.len();
        let mut unresolved = Vec::new();
        for struct_type in pending {
            if skipped.contains(&struct_type.id) {
                continue;
            }
            let Some(ns) = resolve_node_namespace(
                struct_type.namespace.as_deref(),
                &layout.primary,
                &layout.namespace_uris,
                &layout.ns_list,
            ) else {
                skipped.insert(struct_type.id.clone());
                continue;
            };
            let super_type = match struct_type.super_type.as_deref() {
                None => ua::NodeId::ns0(UA_NS0ID_STRUCTURE),
                Some(text) => {
                    if let Some(parent) = all_points.struct_type_by_reference(text) {
                        if let Some((super_ns, super_node, _)) = layout.struct_types.get(&parent.id)
                        {
                            anyhow::ensure!(
                                *super_ns == ns,
                                "StructType {} 与父类型 {} 的 namespace 不一致",
                                struct_type.id,
                                parent.id
                            );
                            super_node.clone()
                        } else if skipped.contains(&parent.id) {
                            skipped.insert(struct_type.id.clone());
                            continue;
                        } else {
                            unresolved.push(struct_type);
                            continue;
                        }
                    } else {
                        text.parse::<ua::NodeId>().with_context(|| {
                            format!(
                                "StructType {} 的 super_type 无法解析: {text}",
                                struct_type.id
                            )
                        })?
                    }
                }
            };
            let (node_id, spec) = add_struct_type_registered(
                server,
                ns,
                super_type,
                struct_type,
                &layout.enum_nodes,
            )?;
            layout
                .struct_types
                .insert(struct_type.id.clone(), (ns, node_id, spec));
            layout
                .struct_configs
                .insert(struct_type.id.clone(), struct_type.clone());
        }
        anyhow::ensure!(
            unresolved.len() < before,
            "StructType super_type 无法解析：父类型不存在或存在循环依赖"
        );
        pending = unresolved;
    }
    Ok(())
}

/// 在线更新结构类型：字段变化时注册前置的新版自定义 UA_DataType（旧版本保留以保护已有
/// Variant/订阅缓存），并更新布局索引；BrowseName 或 super_type 变化时按同 NodeId 重建节点
/// 本体与编码节点；其余元数据直接写属性。
pub(crate) fn update_struct_node(
    server: &Server,
    layout: &mut NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    before: &StructTypeConfig,
    after: &StructTypeConfig,
) -> Result<()> {
    let Some((ns, node_id, _)) = layout.struct_types.get(&after.id).cloned() else {
        return Ok(());
    };
    let browse_changed = before.browse_name() != after.browse_name();
    let old_super = struct_super_node(
        layout,
        points_before,
        ns,
        before.super_type.as_deref(),
        &before.id,
    )?;
    let new_super = struct_super_node(
        layout,
        points_after,
        ns,
        after.super_type.as_deref(),
        &after.id,
    )?;
    let super_changed = old_super != new_super;
    let fields_changed = before.fields != after.fields;
    if fields_changed {
        let encoding_node_id =
            ua::NodeId::string(ns, &format!("{}__Encoding_DefaultBinary", after.id));
        let (description, names, kinds) = struct_type_description(
            ns,
            &after.id,
            &node_id,
            &encoding_node_id,
            after,
            &layout.enum_nodes,
        )?;
        let custom_type = server
            .add_data_type_version(&ua::ExtensionObject::new(&description))
            .with_context(|| format!("更新结构类型 {} 的自定义类型失败", after.id))?;
        layout.struct_types.insert(
            after.id.clone(),
            (
                ns,
                node_id.clone(),
                StructureSpec {
                    data_type: custom_type,
                    names,
                    kinds,
                },
            ),
        );
    }
    if browse_changed || super_changed {
        let detached = detach_type_node_refs(server, &node_id)?;
        let encoding_node_id =
            ua::NodeId::string(ns, &format!("{}__Encoding_DefaultBinary", after.id));
        let _ = server.delete_node(&encoding_node_id);
        server
            .delete_node(&node_id)
            .with_context(|| format!("重建结构类型 {} 前删除旧节点失败", after.id))?;
        add_struct_data_type_node(server, ns, new_super, after)?;
        restore_type_node_refs(server, &node_id, &detached)?;
    } else {
        update_type_metadata(
            server,
            &node_id,
            &after.id,
            (&before.display_name, before.description.as_deref()),
            (&after.display_name, after.description.as_deref()),
        )?;
    }
    layout
        .struct_configs
        .insert(after.id.clone(), after.clone());
    Ok(())
}

/// 在线删除结构类型节点与默认二进制编码节点。
pub(crate) fn remove_struct_node(server: &Server, layout: &mut NodeLayout, id: &str) -> Result<()> {
    layout.struct_configs.remove(id);
    if let Some((ns, node_id, _)) = layout.struct_types.remove(id) {
        detach_type_node_refs(server, &node_id)?;
        let encoding_node_id = ua::NodeId::string(ns, &format!("{id}__Encoding_DefaultBinary"));
        let _ = server.delete_node(&encoding_node_id);
        server
            .delete_node(&node_id)
            .with_context(|| format!("删除结构类型 {id} 的节点失败"))?;
    }
    Ok(())
}

/// 注册单个 ObjectType 节点及其成员声明。
fn add_object_type_node(
    server: &Server,
    ns: u16,
    super_type: ua::NodeId,
    object_type: &ObjectTypeConfig,
    resolver: &TypeMemberResolver<'_>,
) -> Result<ua::NodeId> {
    let display_name = ua::LocalizedText::new("zh-CN", &object_type.display_name)?;
    let mut attributes = ua::ObjectTypeAttributes::default()
        .with_display_name(&display_name)
        .with_is_abstract(object_type.is_abstract);
    if let Some(description) = object_type.description.as_deref() {
        attributes = attributes.with_description(&ua::LocalizedText::new("zh-CN", description)?);
    }
    let node_id = ua::NodeId::string(ns, &object_type.id);
    server
        .add_node(
            Node::new(
                super_type,
                ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                ua::QualifiedName::new(ns, object_type.browse_name()),
                attributes,
            )
            .with_requested_new_node_id(node_id.clone()),
        )
        .with_context(|| format!("注册 ObjectType {} 失败", object_type.id))?;
    for member in &object_type.members {
        add_type_member(server, ns, &node_id, &object_type.id, member, resolver)?;
    }
    Ok(node_id)
}

/// 在线补注册新增的 ObjectType（支持配置内父子依赖分层）。
pub(crate) fn register_object_types(
    server: &Server,
    layout: &mut NodeLayout,
    all_points: &PointsConfig,
    added: &[ObjectTypeConfig],
) -> Result<()> {
    let mut skipped: HashSet<String> = all_points
        .object_types
        .iter()
        .filter(|item| {
            !layout.object_types.contains_key(&item.id)
                && !added.iter().any(|new_item| new_item.id == item.id)
        })
        .map(|item| item.id.clone())
        .collect();
    let mut pending: Vec<&ObjectTypeConfig> = added
        .iter()
        .filter(|item| !layout.object_types.contains_key(&item.id))
        .collect();
    while !pending.is_empty() {
        let before = pending.len();
        let mut unresolved = Vec::new();
        for object_type in pending {
            if skipped.contains(&object_type.id) {
                continue;
            }
            let Some(ns) = resolve_node_namespace(
                object_type.namespace.as_deref(),
                &layout.primary,
                &layout.namespace_uris,
                &layout.ns_list,
            ) else {
                skipped.insert(object_type.id.clone());
                continue;
            };
            let super_type = match object_type.super_type.as_deref() {
                None => ua::NodeId::ns0(UA_NS0ID_BASEOBJECTTYPE),
                Some(text) => {
                    if let Some(parent) = all_points.object_type_by_reference(text) {
                        if let Some((super_ns, super_node)) = layout.object_types.get(&parent.id) {
                            anyhow::ensure!(
                                *super_ns == ns,
                                "ObjectType {} 与父类型 {} 的 namespace 不一致",
                                object_type.id,
                                parent.id
                            );
                            super_node.clone()
                        } else if skipped.contains(&parent.id) {
                            skipped.insert(object_type.id.clone());
                            continue;
                        } else {
                            unresolved.push(object_type);
                            continue;
                        }
                    } else {
                        text.parse::<ua::NodeId>().with_context(|| {
                            format!(
                                "ObjectType {} 的 super_type 无法解析: {text}",
                                object_type.id
                            )
                        })?
                    }
                }
            };
            let node_id = add_object_type_node(
                server,
                ns,
                super_type,
                object_type,
                &layout_member_resolver(layout),
            )?;
            layout
                .object_types
                .insert(object_type.id.clone(), (ns, node_id));
        }
        anyhow::ensure!(
            unresolved.len() < before,
            "ObjectType super_type 无法解析：父类型不存在或存在循环依赖"
        );
        pending = unresolved;
    }
    Ok(())
}

pub(crate) fn remove_object_type_node(
    server: &Server,
    layout: &mut NodeLayout,
    id: &str,
) -> Result<()> {
    if let Some((_, node_id)) = layout.object_types.remove(id) {
        detach_type_node_refs(server, &node_id)?;
        delete_aggregate_children(server, &node_id);
        server
            .delete_node(&node_id)
            .with_context(|| format!("删除 ObjectType {id} 的节点失败"))?;
    }
    Ok(())
}

/// 在线补注册新增的 VariableType（支持配置内父子依赖分层）。
pub(crate) fn register_variable_types(
    server: &Server,
    layout: &mut NodeLayout,
    all_points: &PointsConfig,
    added: &[VariableTypeConfig],
) -> Result<()> {
    let mut skipped: HashSet<String> = all_points
        .variable_types
        .iter()
        .filter(|item| {
            !layout.variable_types.contains_key(&item.id)
                && !added.iter().any(|new_item| new_item.id == item.id)
        })
        .map(|item| item.id.clone())
        .collect();
    let mut pending: Vec<&VariableTypeConfig> = added
        .iter()
        .filter(|item| !layout.variable_types.contains_key(&item.id))
        .collect();
    while !pending.is_empty() {
        let before = pending.len();
        let mut unresolved = Vec::new();
        for variable_type in pending {
            if skipped.contains(&variable_type.id) {
                continue;
            }
            let Some(ns) = resolve_node_namespace(
                variable_type.namespace.as_deref(),
                &layout.primary,
                &layout.namespace_uris,
                &layout.ns_list,
            ) else {
                skipped.insert(variable_type.id.clone());
                continue;
            };
            let super_type = match variable_type.super_type.as_deref() {
                None => ua::NodeId::ns0(UA_NS0ID_BASEDATAVARIABLETYPE),
                Some(text) => {
                    if let Some(parent) = all_points.variable_type_by_reference(text) {
                        if let Some((super_ns, super_node)) = layout.variable_types.get(&parent.id)
                        {
                            anyhow::ensure!(
                                *super_ns == ns,
                                "VariableType {} 与父类型 {} 的 namespace 不一致",
                                variable_type.id,
                                parent.id
                            );
                            super_node.clone()
                        } else if skipped.contains(&parent.id) {
                            skipped.insert(variable_type.id.clone());
                            continue;
                        } else {
                            unresolved.push(variable_type);
                            continue;
                        }
                    } else {
                        text.parse::<ua::NodeId>().with_context(|| {
                            format!(
                                "VariableType {} 的 super_type 无法解析: {text}",
                                variable_type.id
                            )
                        })?
                    }
                }
            };
            let node_id = ua::NodeId::string(ns, &variable_type.id);
            add_variable_type_node(
                server,
                ns,
                super_type,
                variable_type,
                &layout_member_resolver(layout),
            )?;
            layout
                .variable_types
                .insert(variable_type.id.clone(), (ns, node_id));
        }
        anyhow::ensure!(
            unresolved.len() < before,
            "VariableType super_type 无法解析：父类型不存在或存在循环依赖"
        );
        pending = unresolved;
    }
    Ok(())
}

pub(crate) fn remove_variable_type_node(
    server: &Server,
    layout: &mut NodeLayout,
    id: &str,
) -> Result<()> {
    if let Some((_, node_id)) = layout.variable_types.remove(id) {
        detach_type_node_refs(server, &node_id)?;
        delete_aggregate_children(server, &node_id);
        server
            .delete_node(&node_id)
            .with_context(|| format!("删除 VariableType {id} 的节点失败"))?;
    }
    Ok(())
}

/// 更新自定义类型节点的 DisplayName / Description（仅元数据，不重建类型结构）。
pub(crate) fn update_type_metadata(
    server: &Server,
    node_id: &ua::NodeId,
    label: &str,
    before: (&str, Option<&str>),
    after: (&str, Option<&str>),
) -> Result<()> {
    if before.0 != after.0 {
        let display_name = ua::LocalizedText::new("zh-CN", after.0)?;
        server
            .write_display_name(node_id, &display_name)
            .with_context(|| format!("更新自定义类型 {label} 的 DisplayName 失败"))?;
    }
    if before.1 != after.1 {
        let description = ua::LocalizedText::new("zh-CN", after.1.unwrap_or_default())?;
        server
            .write_description(node_id, &description)
            .with_context(|| format!("更新自定义类型 {label} 的 Description 失败"))?;
    }
    Ok(())
}

/// 解析旧自定义类型当前实际持有的父类型引用节点：已迁移的同名父类型优先取布局当前 NodeId，
/// 父类型被删除时退回旧配置命名空间供容错删除使用。
#[allow(clippy::too_many_arguments)]
fn resolve_old_type_super_node(
    layout: &NodeLayout,
    current_types: &HashMap<String, (u16, ua::NodeId)>,
    is_configured_type: impl Fn(&str) -> bool,
    namespace: Option<&str>,
    super_type: Option<&str>,
    default_node_id: u32,
    owner_kind: &str,
    owner_id: &str,
    fallback_ns: u16,
) -> Result<ua::NodeId> {
    match super_type {
        None => Ok(ua::NodeId::ns0(default_node_id)),
        Some(text) => {
            if let Some((_, node_id)) = current_types.get(text) {
                return Ok(node_id.clone());
            }
            if let Ok(node_id) = text.parse::<ua::NodeId>() {
                if let Some(identifier) = node_id
                    .as_string()
                    .and_then(|(_, value)| value.as_str().map(str::to_owned))
                    && let Some((_, migrated)) = current_types.get(&identifier)
                {
                    return Ok(migrated.clone());
                }
                return Ok(node_id);
            }
            if is_configured_type(text) {
                let ns = old_config_namespace(layout, namespace, fallback_ns);
                return Ok(ua::NodeId::string(ns, text));
            }
            text.parse::<ua::NodeId>()
                .with_context(|| format!("{owner_kind} {owner_id} 的 super_type 无法解析: {text}"))
        }
    }
}

/// 解析 ObjectType 的父类型节点：配置内自定义类型（含按标识符映射的字符串 NodeId）优先，
/// 否则按 NodeId 解析。
fn object_type_super_node(
    layout: &NodeLayout,
    points: &PointsConfig,
    ns: u16,
    super_type: Option<&str>,
    owner_id: &str,
) -> Result<ua::NodeId> {
    match super_type {
        None => Ok(ua::NodeId::ns0(UA_NS0ID_BASEOBJECTTYPE)),
        Some(text) => {
            if let Some(parent) = points.object_type_by_reference(text) {
                let (super_ns, super_node) =
                    layout.object_types.get(&parent.id).with_context(|| {
                        format!("ObjectType {owner_id} 的父类型 {} 未注册", parent.id)
                    })?;
                anyhow::ensure!(
                    *super_ns == ns,
                    "ObjectType {owner_id} 与父类型 {} 的 namespace 不一致",
                    parent.id
                );
                Ok(super_node.clone())
            } else {
                text.parse::<ua::NodeId>().with_context(|| {
                    format!("ObjectType {owner_id} 的 super_type 无法解析: {text}")
                })
            }
        }
    }
}

/// 解析 VariableType 的父类型节点：配置内自定义类型（含按标识符映射的字符串 NodeId）优先，
/// 否则按 NodeId 解析。
fn variable_type_super_node(
    layout: &NodeLayout,
    points: &PointsConfig,
    ns: u16,
    super_type: Option<&str>,
    owner_id: &str,
) -> Result<ua::NodeId> {
    match super_type {
        None => Ok(ua::NodeId::ns0(UA_NS0ID_BASEDATAVARIABLETYPE)),
        Some(text) => {
            if let Some(parent) = points.variable_type_by_reference(text) {
                let (super_ns, super_node) =
                    layout.variable_types.get(&parent.id).with_context(|| {
                        format!("VariableType {owner_id} 的父类型 {} 未注册", parent.id)
                    })?;
                anyhow::ensure!(
                    *super_ns == ns,
                    "VariableType {owner_id} 与父类型 {} 的 namespace 不一致",
                    parent.id
                );
                Ok(super_node.clone())
            } else {
                text.parse::<ua::NodeId>().with_context(|| {
                    format!("VariableType {owner_id} 的 super_type 无法解析: {text}")
                })
            }
        }
    }
}

/// 在线更新 ObjectType：元数据、abstract、父类型、成员声明与 BrowseName；
/// BrowseName 变化通过摘除子类型/实例引用后按同 NodeId 重建节点实现，已有实例成员由外部同步。
pub(crate) fn update_object_type_node(
    server: &Server,
    layout: &NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    before: &ObjectTypeConfig,
    after: &ObjectTypeConfig,
) -> Result<()> {
    let Some((ns, node_id)) = layout.object_types.get(&after.id).cloned() else {
        return Ok(());
    };
    if before.browse_name() != after.browse_name() {
        let super_type = object_type_super_node(
            layout,
            points_after,
            ns,
            after.super_type.as_deref(),
            &after.id,
        )?;
        let detached = detach_type_node_refs(server, &node_id)?;
        delete_aggregate_children(server, &node_id);
        server
            .delete_node(&node_id)
            .with_context(|| format!("重建 ObjectType {} 前删除旧节点失败", after.id))?;
        add_object_type_node(
            server,
            ns,
            super_type,
            after,
            &layout_member_resolver(layout),
        )?;
        restore_type_node_refs(server, &node_id, &detached)?;
        return Ok(());
    }
    update_type_metadata(
        server,
        &node_id,
        &after.id,
        (&before.display_name, before.description.as_deref()),
        (&after.display_name, after.description.as_deref()),
    )?;
    if before.is_abstract != after.is_abstract {
        server
            .write_is_abstract(&node_id, after.is_abstract)
            .with_context(|| format!("更新 ObjectType {} 的 IsAbstract 失败", after.id))?;
    }
    if before.super_type != after.super_type {
        let old_super = resolve_old_type_super_node(
            layout,
            &layout.object_types,
            |text| points_before.object_type_by_reference(text).is_some(),
            before.namespace.as_deref(),
            before.super_type.as_deref(),
            UA_NS0ID_BASEOBJECTTYPE,
            "ObjectType",
            &after.id,
            ns,
        )?;
        let new_super = object_type_super_node(
            layout,
            points_after,
            ns,
            after.super_type.as_deref(),
            &after.id,
        )?;
        if old_super != new_super {
            server
                .delete_reference_if_exists(
                    &old_super,
                    &ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                    &node_id.clone().into(),
                    true,
                    true,
                )
                .with_context(|| format!("移除 ObjectType {} 的旧父类型引用失败", after.id))?;
            server
                .add_reference(
                    &new_super,
                    &ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                    &node_id.clone().into(),
                    true,
                )
                .with_context(|| format!("添加 ObjectType {} 的新父类型引用失败", after.id))?;
        }
    }
    if before.members != after.members {
        delete_aggregate_children(server, &node_id);
        for member in &after.members {
            add_type_member(
                server,
                ns,
                &node_id,
                &after.id,
                member,
                &layout_member_resolver(layout),
            )?;
        }
    }
    Ok(())
}

/// 在线更新 VariableType：元数据、abstract、父类型、成员声明与数据类型属性。
pub(crate) fn update_variable_type_node(
    server: &Server,
    layout: &NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    before: &VariableTypeConfig,
    after: &VariableTypeConfig,
) -> Result<()> {
    let Some((ns, node_id)) = layout.variable_types.get(&after.id).cloned() else {
        return Ok(());
    };
    if before.data_type != after.data_type
        || before.enum_type != after.enum_type
        || before.struct_type != after.struct_type
        || before.browse_name() != after.browse_name()
    {
        // open62541 拒绝直接修改 VariableType 的 DataType/BrowseName：
        // 摘除子类型与实例引用后按新属性重建同 NodeId 的类型节点，再恢复引用即可。
        let super_type = variable_type_super_node(
            layout,
            points_after,
            ns,
            after.super_type.as_deref(),
            &after.id,
        )?;
        let detached = detach_type_node_refs(server, &node_id)?;
        delete_aggregate_children(server, &node_id);
        server
            .delete_node(&node_id)
            .with_context(|| format!("重建 VariableType {} 前删除旧节点失败", after.id))?;
        add_variable_type_node(
            server,
            ns,
            super_type,
            after,
            &layout_member_resolver(layout),
        )?;
        restore_type_node_refs(server, &node_id, &detached)?;
        return Ok(());
    }
    update_type_metadata(
        server,
        &node_id,
        &after.id,
        (&before.display_name, before.description.as_deref()),
        (&after.display_name, after.description.as_deref()),
    )?;
    if before.is_abstract != after.is_abstract {
        server
            .write_is_abstract(&node_id, after.is_abstract)
            .with_context(|| format!("更新 VariableType {} 的 IsAbstract 失败", after.id))?;
    }
    if before.super_type != after.super_type {
        let old_super = resolve_old_type_super_node(
            layout,
            &layout.variable_types,
            |text| points_before.variable_type_by_reference(text).is_some(),
            before.namespace.as_deref(),
            before.super_type.as_deref(),
            UA_NS0ID_BASEDATAVARIABLETYPE,
            "VariableType",
            &after.id,
            ns,
        )?;
        let new_super = variable_type_super_node(
            layout,
            points_after,
            ns,
            after.super_type.as_deref(),
            &after.id,
        )?;
        if old_super != new_super {
            server
                .delete_reference_if_exists(
                    &old_super,
                    &ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                    &node_id.clone().into(),
                    true,
                    true,
                )
                .with_context(|| format!("移除 VariableType {} 的旧父类型引用失败", after.id))?;
            server
                .add_reference(
                    &new_super,
                    &ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE),
                    &node_id.clone().into(),
                    true,
                )
                .with_context(|| format!("添加 VariableType {} 的新父类型引用失败", after.id))?;
        }
    }
    if before.members != after.members {
        delete_aggregate_children(server, &node_id);
        for member in &after.members {
            add_type_member(
                server,
                ns,
                &node_id,
                &after.id,
                member,
                &layout_member_resolver(layout),
            )?;
        }
    }
    Ok(())
}

/// 类型成员变化后同步仍使用同一类型定义的对象实例成员。
pub(crate) fn sync_object_type_instances(
    server: &Server,
    layout: &NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
) -> Result<()> {
    for object in &points_after.objects {
        let Some(before) = points_before
            .objects
            .iter()
            .find(|item| item.id == object.id)
        else {
            continue;
        };
        // 类型定义本身变化的实例由对象更新路径统一替换成员，避免重复操作。
        if before.type_definition != object.type_definition {
            continue;
        }
        let Some((ns, node_id)) = layout.objects.get(&object.id) else {
            continue;
        };
        let old_members =
            collect_object_type_members(points_before, before.type_definition.as_deref());
        let new_members =
            collect_object_type_members(points_after, object.type_definition.as_deref());
        replace_type_members(
            server,
            *ns,
            node_id,
            &object.id,
            &old_members,
            &new_members,
            &layout_member_resolver(layout),
        )?;
    }
    Ok(())
}

/// 类型成员变化后同步仍使用同一类型定义的点位实例成员。
pub(crate) fn sync_variable_type_instances(
    server: &Server,
    layout: &NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
) -> Result<()> {
    for point in &points_after.points {
        let Some(before) = points_before.points.iter().find(|item| item.id == point.id) else {
            continue;
        };
        if before.type_definition != point.type_definition {
            continue;
        }
        if !point_node_registered(layout, points_after, point) {
            continue;
        }
        let Some(ns) = resolve_node_namespace(
            point.namespace.as_deref(),
            &layout.primary,
            &layout.namespace_uris,
            &layout.ns_list,
        ) else {
            continue;
        };
        let node_id = ua::NodeId::string(ns, &point.id);
        let old_members =
            collect_variable_type_members(points_before, before.type_definition.as_deref());
        let new_members =
            collect_variable_type_members(points_after, point.type_definition.as_deref());
        replace_type_members(
            server,
            ns,
            &node_id,
            &point.id,
            &old_members,
            &new_members,
            &layout_member_resolver(layout),
        )?;
    }
    Ok(())
}

/// 收集对象类型（含配置内父类型链）最终生效的成员声明；同名成员由子类型覆盖。
/// 类型定义与链上 `super_type` 均支持配置内类型 ID 或按标识符映射的字符串 NodeId。
fn collect_object_type_members(
    points: &PointsConfig,
    type_definition: Option<&str>,
) -> Vec<comm_points::TypeMemberConfig> {
    let mut chain: Vec<&comm_points::ObjectTypeConfig> = Vec::new();
    let mut current = type_definition;
    let mut visited = HashSet::new();
    while let Some(reference) = current {
        let Some(definition) = points.object_type_by_reference(reference) else {
            break;
        };
        if !visited.insert(definition.id.clone()) {
            break;
        }
        chain.push(definition);
        current = definition
            .super_type
            .as_deref()
            .filter(|super_type| points.object_type_by_reference(super_type).is_some());
    }
    flatten_type_members(chain.into_iter().rev().flat_map(|item| item.members.iter()))
}

/// 收集变量类型（含配置内父类型链）最终生效的成员声明；同名成员由子类型覆盖。
fn collect_variable_type_members(
    points: &PointsConfig,
    type_definition: Option<&str>,
) -> Vec<comm_points::TypeMemberConfig> {
    let mut chain: Vec<&comm_points::VariableTypeConfig> = Vec::new();
    let mut current = type_definition;
    let mut visited = HashSet::new();
    while let Some(reference) = current {
        let Some(definition) = points.variable_type_by_reference(reference) else {
            break;
        };
        if !visited.insert(definition.id.clone()) {
            break;
        }
        chain.push(definition);
        current = definition
            .super_type
            .as_deref()
            .filter(|super_type| points.variable_type_by_reference(super_type).is_some());
    }
    flatten_type_members(chain.into_iter().rev().flat_map(|item| item.members.iter()))
}

fn flatten_type_members<'a>(
    members: impl Iterator<Item = &'a comm_points::TypeMemberConfig>,
) -> Vec<comm_points::TypeMemberConfig> {
    let mut result: Vec<comm_points::TypeMemberConfig> = Vec::new();
    for member in members {
        if let Some(existing) = result
            .iter_mut()
            .find(|item| item.browse_name == member.browse_name)
        {
            *existing = member.clone();
        } else {
            result.push(member.clone());
        }
    }
    result
}

/// 在实例（对象/点位）上同步类型定义成员：删除旧类型成员并补建新类型成员。
fn replace_type_members(
    server: &Server,
    ns: u16,
    instance_node_id: &ua::NodeId,
    owner_id: &str,
    old_members: &[comm_points::TypeMemberConfig],
    new_members: &[comm_points::TypeMemberConfig],
    resolver: &TypeMemberResolver<'_>,
) -> Result<()> {
    if old_members == new_members {
        return Ok(());
    }
    if !old_members.is_empty() {
        let (references, _) = server
            .browse(
                64,
                &ua::BrowseDescription::default()
                    .with_node_id(instance_node_id)
                    .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_AGGREGATES))
                    .with_include_subtypes(true),
            )
            .with_context(|| format!("浏览实例 {owner_id} 的旧类型成员失败"))?;
        for reference in references {
            let child_name = reference.browse_name().name();
            let child_name = child_name.as_str();
            if old_members
                .iter()
                .any(|member| child_name == Some(member.browse_name.as_str()))
            {
                let child = reference.node_id().node_id().clone();
                delete_node_tree(server, &child).with_context(|| {
                    format!(
                        "删除实例 {owner_id} 的旧类型成员 {} 失败",
                        child_name.unwrap_or("<unnamed>")
                    )
                })?;
            }
        }
    }
    for member in new_members {
        add_instance_member(server, ns, instance_node_id, owner_id, member, resolver)?;
    }
    Ok(())
}

fn add_instance_member(
    server: &Server,
    ns: u16,
    parent_node_id: &ua::NodeId,
    owner_id: &str,
    member: &comm_points::TypeMemberConfig,
    resolver: &TypeMemberResolver<'_>,
) -> Result<()> {
    let data_type = resolver.data_type(ns, member)?;
    let value_rank = member.data_type.value_rank().unwrap_or(-1);
    let access = match member.access.as_ref().unwrap_or(&PointAccess::ReadOnly) {
        PointAccess::ReadOnly => ua::AccessLevelType::NONE.with_current_read(true),
        PointAccess::ReadWrite => ua::AccessLevelType::NONE
            .with_current_read(true)
            .with_current_write(true),
    };
    let display_name = ua::LocalizedText::new("zh-CN", member.display_name())?;
    let mut attributes = ua::VariableAttributes::default()
        .with_data_type(&data_type)
        .with_value_rank(value_rank)
        .with_access_level(&access)
        .with_display_name(&display_name);
    if value_rank == 1 {
        attributes = attributes.with_array_dimensions(&[0]);
    }
    if let Some(description) = member.description.as_deref() {
        attributes = attributes.with_description(&ua::LocalizedText::new("zh-CN", description)?);
    }
    let reference_type = if member.property {
        ua::NodeId::ns0(UA_NS0ID_HASPROPERTY)
    } else {
        ua::NodeId::ns0(UA_NS0ID_HASCOMPONENT)
    };
    let member_node_id = server
        .add_variable_node(VariableNode {
            requested_new_node_id: None,
            parent_node_id: parent_node_id.clone(),
            reference_type_id: reference_type,
            browse_name: ua::QualifiedName::new(ns, &member.browse_name),
            type_definition: ua::NodeId::ns0(UA_NS0ID_BASEDATAVARIABLETYPE),
            attributes,
        })
        .with_context(|| format!("为实例 {owner_id} 创建类型成员 {} 失败", member.browse_name))?;
    if let Some(variant) = resolver.initial_variant(member)? {
        server
            .write_value(&member_node_id, &variant)
            .with_context(|| {
                format!(
                    "写入实例 {owner_id} 成员 {} 的 initial_value 失败",
                    member.browse_name
                )
            })?;
    }
    if let Some(unit) = member.engineering_unit.as_deref() {
        let member_owner = format!("{owner_id}.{}", member.browse_name);
        add_eu_property_node(
            server,
            ns,
            &member_node_id,
            &member_owner,
            unit,
            member.engineering_unit_id.unwrap_or(0),
        )?;
    }
    Ok(())
}

/// 按当前端点的命名空间映射解析配置项实际生效的命名空间索引；未暴露时返回 `None`。
pub(crate) fn resolve_layout_namespace(
    layout: &NodeLayout,
    namespace: Option<&str>,
) -> Option<u16> {
    resolve_node_namespace(
        namespace,
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    )
}

/// 解析配置项在旧/新配置间实际生效的命名空间索引变化；未变化或未暴露时返回 `None`。
pub(crate) fn namespace_transition(
    old: Option<&str>,
    new: Option<&str>,
    layout: &NodeLayout,
) -> Option<(u16, u16)> {
    if old == new {
        return None;
    }
    let old_ns = resolve_node_namespace(
        old,
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    )?;
    let new_ns = resolve_node_namespace(
        new,
        &layout.primary,
        &layout.namespace_uris,
        &layout.ns_list,
    )?;
    (old_ns != new_ns).then_some((old_ns, new_ns))
}

/// 命名空间增量迁移的附加结果，供后续成员值/DataType 属性刷新使用。
pub(crate) struct NamespaceRelocation {
    /// 发生命名空间迁移的枚举：id → 旧自定义 UA_DataType。
    pub(crate) old_enum_types: HashMap<String, CustomDataType>,
    /// 是否有枚举或结构类型的 DataType 节点发生 NodeId 迁移。
    pub(crate) custom_type_nodes_moved: bool,
}

fn node_id_namespace(node_id: &ua::NodeId) -> Option<u16> {
    if let Some((ns, _)) = node_id.as_string() {
        return Some(ns);
    }
    if let Some((ns, _)) = node_id.as_numeric() {
        return Some(ns);
    }
    if let Some((ns, _)) = node_id.as_guid() {
        return Some(ns);
    }
    node_id.as_byte_string().map(|(ns, _)| ns)
}

fn remap_node_id(node_id: &ua::NodeId, old_ns: u16, new_ns: u16) -> Result<ua::NodeId> {
    let Some(ns) = node_id_namespace(node_id) else {
        anyhow::bail!("无法识别节点 NodeId 的 namespace: {node_id}");
    };
    if ns != old_ns {
        return Ok(node_id.clone());
    }
    if let Some((_, text)) = node_id.as_string() {
        let text = text
            .as_str()
            .with_context(|| format!("节点 {node_id} 的字符串标识无效"))?;
        return Ok(ua::NodeId::string(new_ns, text));
    }
    if let Some((_, numeric)) = node_id.as_numeric() {
        return Ok(ua::NodeId::numeric(new_ns, numeric));
    }
    anyhow::bail!("不支持迁移该标识类型的节点 NodeId: {node_id}");
}

fn replace_node_id(node_id: &ua::NodeId, old_id: &ua::NodeId, new_id: &ua::NodeId) -> ua::NodeId {
    if node_id == old_id {
        new_id.clone()
    } else {
        node_id.clone()
    }
}

/// 迁移单个节点的 NodeId/BrowseName namespace，同时摘除并恢复全部双向引用，
/// 让其他节点引用中缓存的目标 BrowseName 哈希同步刷新。
fn relocate_node_preserving_refs(
    server: &Server,
    old_id: &ua::NodeId,
    new_id: &ua::NodeId,
    transition: (u16, u16),
) -> Result<()> {
    let raw_references = collect_all_node_references(server, old_id)?;
    let mut detached = Vec::new();
    let mut seen = HashSet::new();
    for reference in raw_references {
        let target = reference.node_id().node_id().clone();
        if target == *old_id {
            continue;
        }
        let reference_type = reference.reference_type_id().clone();
        let (source, target) = if reference.is_forward() {
            (old_id.clone(), target)
        } else {
            (target, old_id.clone())
        };
        if seen.insert((source.clone(), reference_type.clone(), target.clone())) {
            detached.push(DetachedNodeRef {
                source,
                reference_type,
                target,
            });
        }
    }
    for reference in &detached {
        server
            .delete_reference(
                &reference.source,
                &reference.reference_type,
                &reference.target.clone().into(),
                true,
                false,
            )
            .map_err(|error| {
                anyhow::anyhow!(
                    "摘除待迁移节点 {old_id} 的引用失败 ({} -> {} via {}): {error}",
                    reference.source,
                    reference.target,
                    reference.reference_type
                )
            })?;
        // 双向引用按方向逐一摘除；部分 ns0 目标节点未保存反向引用时忽略缺失。
        let _ = server.delete_reference(
            &reference.target,
            &reference.reference_type,
            &reference.source.clone().into(),
            false,
            false,
        );
    }
    server
        .relocate_node(old_id, new_id, Some(transition))
        .with_context(|| format!("迁移节点 {old_id} -> {new_id} 失败"))?;
    for reference in &detached {
        let source = replace_node_id(&reference.source, old_id, new_id);
        let target = replace_node_id(&reference.target, old_id, new_id);
        server
            .add_reference(&source, &reference.reference_type, &target.into(), true)
            .with_context(|| format!("恢复待迁移节点 {new_id} 的引用失败"))?;
    }
    Ok(())
}

/// 递归收集某个配置节点拥有的聚合子树（成员声明、实例成员、元数据属性等），
/// 仅跟踪本命名空间节点与 open62541 自动生成 numeric ns0 成员节点。
fn plan_owned_subtree(
    server: &Server,
    root: &ua::NodeId,
    transition: (u16, u16),
    planned: &mut HashMap<ua::NodeId, (ua::NodeId, (u16, u16))>,
    order: &mut Vec<ua::NodeId>,
) -> Result<()> {
    let mut stack = vec![root.clone()];
    while let Some(old_id) = stack.pop() {
        let new_id = remap_node_id(&old_id, transition.0, transition.1)?;
        if let Some((existing_new, existing_transition)) = planned.get(&old_id) {
            anyhow::ensure!(
                *existing_new == new_id && *existing_transition == transition,
                "节点 {old_id} 的命名空间迁移冲突"
            );
            continue;
        }
        planned.insert(old_id.clone(), (new_id, transition));
        order.push(old_id.clone());
        let (references, _) = server
            .browse(
                4096,
                &ua::BrowseDescription::default()
                    .with_node_id(&old_id)
                    .with_browse_direction(&ua::BrowseDirection::FORWARD)
                    .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_AGGREGATES))
                    .with_include_subtypes(true),
            )
            .with_context(|| format!("浏览待迁移节点 {old_id} 的聚合子节点失败"))?;
        for reference in references {
            let child = reference.node_id().node_id().clone();
            if child == old_id {
                continue;
            }
            let Some(ns) = node_id_namespace(&child) else {
                continue;
            };
            if ns == transition.0 || (ns == 0 && child.is_numeric()) {
                stack.push(child);
            }
        }
    }
    Ok(())
}

fn rebuild_variable_type_node(
    server: &Server,
    layout: &NodeLayout,
    points: &PointsConfig,
    variable_type: &VariableTypeConfig,
) -> Result<()> {
    let Some((ns, node_id)) = layout.variable_types.get(&variable_type.id).cloned() else {
        return Ok(());
    };
    let super_type = variable_type_super_node(
        layout,
        points,
        ns,
        variable_type.super_type.as_deref(),
        &variable_type.id,
    )?;
    let detached = detach_type_node_refs(server, &node_id)?;
    delete_aggregate_children(server, &node_id);
    server
        .delete_node(&node_id)
        .with_context(|| format!("重建 VariableType {} 前删除旧节点失败", variable_type.id))?;
    add_variable_type_node(
        server,
        ns,
        super_type,
        variable_type,
        &layout_member_resolver(layout),
    )?;
    restore_type_node_refs(server, &node_id, &detached)?;
    Ok(())
}

/// 迁移父对象前先摘除本次要改挂到其他父对象的子节点旧层级引用。
///
/// open62541 的聚合子树迁移会沿旧父对象的 Organizes/HasComponent 把同命名空间子节点一起带走；
/// 若子节点本次仅改挂而未随父迁移，必须提前断开旧引用，避免被父对象迁移误带到新命名空间。
fn detach_reparented_children_before_relocation(
    server: &Server,
    layout: &NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
) -> Result<()> {
    for old in &points_before.objects {
        let Some(next) = points_after.objects.iter().find(|item| item.id == old.id) else {
            continue;
        };
        if next.parent == old.parent {
            continue;
        }
        let Some(parent_id) = old.parent.as_deref() else {
            continue;
        };
        let Some((parent_ns, parent_node_id)) = layout.objects.get(parent_id).cloned() else {
            continue;
        };
        let Some((child_ns, child_node_id)) = layout.objects.get(&old.id).cloned() else {
            continue;
        };
        if child_ns != parent_ns {
            continue;
        }
        server
            .delete_reference_if_exists(
                &parent_node_id,
                &ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
                &child_node_id.into(),
                true,
                true,
            )
            .with_context(|| {
                format!(
                    "命名空间迁移前摘除父对象 {parent_id} 下子对象 {} 的旧父引用失败",
                    old.id
                )
            })?;
    }
    for old in &points_before.points {
        let Some(next) = points_after.points.iter().find(|item| item.id == old.id) else {
            continue;
        };
        if next.parent == old.parent {
            continue;
        }
        let Some((parent_ns, parent_node_id)) = layout.objects.get(&old.parent).cloned() else {
            continue;
        };
        let child_ns = old_config_namespace(layout, old.namespace.as_deref(), parent_ns);
        if child_ns != parent_ns {
            continue;
        }
        let child_node_id = ua::NodeId::string(child_ns, &old.id);
        server
            .delete_reference_if_exists(
                &parent_node_id,
                &ua::NodeId::ns0(UA_NS0ID_HASCOMPONENT),
                &child_node_id.into(),
                true,
                true,
            )
            .with_context(|| {
                format!(
                    "命名空间迁移前摘除父对象 {} 下点位 {} 的旧父引用失败",
                    old.parent, old.id
                )
            })?;
    }
    Ok(())
}

/// 把本次重载中发生实际命名空间索引变化的节点迁移到新 namespace：
/// 原位迁移 NodeId/BrowseName 并保留节点上下文与引用，更新布局索引与自定义 UA_DataType，
/// 重建引用了被迁移自定义类型的 ObjectType/VariableType 声明，刷新被迁移点位的数据源与授权。
#[allow(clippy::too_many_arguments)]
pub(crate) fn relocate_namespaces(
    server: &Server,
    layout: &mut NodeLayout,
    points_before: &PointsConfig,
    points_after: &PointsConfig,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
    write_back: Option<&comm_core::WriteBackQueue>,
    history: &HistorySlot,
    authorization: Option<&Authorization>,
    old_struct_specs: &mut HashMap<String, StructureSpec>,
) -> Result<NamespaceRelocation> {
    detach_reparented_children_before_relocation(server, layout, points_before, points_after)?;
    let mut roots: Vec<(ua::NodeId, (u16, u16))> = Vec::new();
    let mut moved_objects: Vec<(String, u16, ua::NodeId)> = Vec::new();
    let mut moved_object_types: Vec<(String, u16, ua::NodeId)> = Vec::new();
    let mut moved_variable_types: Vec<(String, u16, ua::NodeId)> = Vec::new();
    let mut moved_event_types: Vec<(String, u16, ua::NodeId)> = Vec::new();
    let mut moved_enums: Vec<(String, u16, ua::NodeId)> = Vec::new();
    let mut moved_structs: Vec<(String, u16, ua::NodeId)> = Vec::new();
    let mut relocated_points = HashSet::new();
    let mut old_point_nodes: HashMap<String, ua::NodeId> = HashMap::new();
    let mut old_enum_types: HashMap<String, CustomDataType> = HashMap::new();

    // 先捕获旧结构规格：字段变化、结构自身迁移、或字段引用枚举迁移都会改变 UA_DataType 指针。
    for item in &points_after.struct_types {
        if let Some(before) = points_before
            .struct_types
            .iter()
            .find(|old| old.id == item.id)
            && before.fields != item.fields
            && let Some((_, _, spec)) = layout.struct_types.get(&item.id)
        {
            old_struct_specs
                .entry(item.id.clone())
                .or_insert_with(|| spec.clone());
        }
    }

    for object in &points_after.objects {
        let Some(before) = points_before.objects.iter().find(|old| old.id == object.id) else {
            continue;
        };
        let Some(transition) = namespace_transition(
            before.namespace.as_deref(),
            object.namespace.as_deref(),
            layout,
        ) else {
            continue;
        };
        let Some((old_ns, old_node)) = layout.objects.get(&object.id).cloned() else {
            continue;
        };
        anyhow::ensure!(
            old_ns == transition.0,
            "对象 {} 布局命名空间与旧配置不一致",
            object.id
        );
        moved_objects.push((
            object.id.clone(),
            transition.1,
            ua::NodeId::string(transition.1, &object.id),
        ));
        roots.push((old_node, transition));
    }

    for point in &points_after.points {
        let Some(before) = points_before.points.iter().find(|old| old.id == point.id) else {
            continue;
        };
        let Some(transition) = namespace_transition(
            before.namespace.as_deref(),
            point.namespace.as_deref(),
            layout,
        ) else {
            continue;
        };
        if !point_node_registered(layout, points_before, before) {
            continue;
        }
        let old_node = ua::NodeId::string(transition.0, &point.id);
        relocated_points.insert(point.id.clone());
        old_point_nodes.insert(point.id.clone(), old_node.clone());
        roots.push((old_node, transition));
    }

    for item in &points_after.enums {
        let Some(before) = points_before.enums.iter().find(|old| old.id == item.id) else {
            continue;
        };
        let Some(transition) = namespace_transition(
            before.namespace.as_deref(),
            item.namespace.as_deref(),
            layout,
        ) else {
            continue;
        };
        let Some((old_ns, old_node, old_custom)) = layout.enum_nodes.get(&item.id).cloned() else {
            continue;
        };
        anyhow::ensure!(
            old_ns == transition.0,
            "枚举 {} 布局命名空间与旧配置不一致",
            item.id
        );
        old_enum_types.insert(item.id.clone(), old_custom);
        moved_enums.push((
            item.id.clone(),
            transition.1,
            ua::NodeId::string(transition.1, &item.id),
        ));
        roots.push((old_node, transition));
    }

    for item in &points_after.struct_types {
        let Some(before) = points_before
            .struct_types
            .iter()
            .find(|old| old.id == item.id)
        else {
            continue;
        };
        let Some(transition) = namespace_transition(
            before.namespace.as_deref(),
            item.namespace.as_deref(),
            layout,
        ) else {
            continue;
        };
        let Some((old_ns, old_node, old_spec)) = layout.struct_types.get(&item.id).cloned() else {
            continue;
        };
        anyhow::ensure!(
            old_ns == transition.0,
            "结构类型 {} 布局命名空间与旧配置不一致",
            item.id
        );
        old_struct_specs
            .entry(item.id.clone())
            .or_insert_with(|| old_spec.clone());
        let encoding_old =
            ua::NodeId::string(old_ns, &format!("{}__Encoding_DefaultBinary", item.id));
        moved_structs.push((
            item.id.clone(),
            transition.1,
            ua::NodeId::string(transition.1, &item.id),
        ));
        roots.push((old_node, transition));
        roots.push((encoding_old, transition));
    }

    for item in &points_after.object_types {
        let Some(before) = points_before
            .object_types
            .iter()
            .find(|old| old.id == item.id)
        else {
            continue;
        };
        let Some(transition) = namespace_transition(
            before.namespace.as_deref(),
            item.namespace.as_deref(),
            layout,
        ) else {
            continue;
        };
        let Some((old_ns, old_node)) = layout.object_types.get(&item.id).cloned() else {
            continue;
        };
        anyhow::ensure!(
            old_ns == transition.0,
            "ObjectType {} 布局命名空间与旧配置不一致",
            item.id
        );
        moved_object_types.push((
            item.id.clone(),
            transition.1,
            ua::NodeId::string(transition.1, &item.id),
        ));
        roots.push((old_node, transition));
    }

    for item in &points_after.variable_types {
        let Some(before) = points_before
            .variable_types
            .iter()
            .find(|old| old.id == item.id)
        else {
            continue;
        };
        let Some(transition) = namespace_transition(
            before.namespace.as_deref(),
            item.namespace.as_deref(),
            layout,
        ) else {
            continue;
        };
        let Some((old_ns, old_node)) = layout.variable_types.get(&item.id).cloned() else {
            continue;
        };
        anyhow::ensure!(
            old_ns == transition.0,
            "VariableType {} 布局命名空间与旧配置不一致",
            item.id
        );
        moved_variable_types.push((
            item.id.clone(),
            transition.1,
            ua::NodeId::string(transition.1, &item.id),
        ));
        roots.push((old_node, transition));
    }

    for item in &points_after.event_types {
        let Some(before) = points_before
            .event_types
            .iter()
            .find(|old| old.id == item.id)
        else {
            continue;
        };
        let Some(transition) = namespace_transition(
            before.namespace.as_deref(),
            item.namespace.as_deref(),
            layout,
        ) else {
            continue;
        };
        let Some((old_ns, old_node)) = layout.event_types.get(&item.id).cloned() else {
            continue;
        };
        anyhow::ensure!(
            old_ns == transition.0,
            "EventType {} 布局命名空间与旧配置不一致",
            item.id
        );
        moved_event_types.push((
            item.id.clone(),
            transition.1,
            ua::NodeId::string(transition.1, &item.id),
        ));
        roots.push((old_node, transition));
    }

    // 枚举迁移会影响结构字段引用的枚举 DataType NodeId；结构自身未迁移时也需前置新版。
    let moved_enum_ids: HashSet<String> = moved_enums.iter().map(|(id, _, _)| id.clone()).collect();
    let moved_struct_ids: HashSet<String> =
        moved_structs.iter().map(|(id, _, _)| id.clone()).collect();
    let mut dependent_structs: Vec<(String, StructTypeConfig)> = Vec::new();
    for item in &points_after.struct_types {
        if moved_struct_ids.contains(&item.id) {
            continue;
        }
        let Some(before) = points_before
            .struct_types
            .iter()
            .find(|old| old.id == item.id)
        else {
            continue;
        };
        let references_moved_enum = before.fields.iter().any(|field| {
            field.data_type == PointDataType::Enum
                && field
                    .enum_type
                    .as_deref()
                    .is_some_and(|id| moved_enum_ids.contains(id))
        });
        if !references_moved_enum {
            continue;
        }
        let Some((_, _, old_spec)) = layout.struct_types.get(&item.id).cloned() else {
            continue;
        };
        old_struct_specs.entry(item.id.clone()).or_insert(old_spec);
        dependent_structs.push((item.id.clone(), before.clone()));
    }

    if !roots.is_empty() {
        let mut planned: HashMap<ua::NodeId, (ua::NodeId, (u16, u16))> = HashMap::new();
        let mut order = Vec::new();
        for (root, transition) in &roots {
            plan_owned_subtree(server, root, *transition, &mut planned, &mut order)?;
        }
        for old_id in order {
            let (new_id, transition) = planned
                .get(&old_id)
                .cloned()
                .with_context(|| format!("缺少节点 {old_id} 的迁移计划"))?;
            relocate_node_preserving_refs(server, &old_id, &new_id, transition)?;
        }
    }

    for (id, new_ns, new_node) in moved_objects {
        layout.objects.insert(id, (new_ns, new_node));
    }
    for (id, new_ns, new_node) in moved_object_types {
        layout.object_types.insert(id, (new_ns, new_node));
    }
    for (id, new_ns, new_node) in moved_variable_types {
        layout.variable_types.insert(id, (new_ns, new_node));
    }
    for (id, new_ns, new_node) in moved_event_types {
        layout.event_types.insert(id, (new_ns, new_node));
    }

    for (id, new_ns, new_node) in &moved_enums {
        let after = points_after
            .enums
            .iter()
            .find(|item| item.id == *id)
            .with_context(|| format!("找不到枚举 {id} 的新配置"))?;
        let description = enum_type_description(*new_ns, new_node, after)?;
        let custom_type = server
            .register_data_type_description(new_node, &ua::ExtensionObject::new(&description))
            .with_context(|| format!("迁移枚举 {id} 的自定义类型失败"))?;
        layout
            .enum_nodes
            .insert(id.clone(), (*new_ns, new_node.clone(), custom_type));
        layout.enum_configs.insert(id.clone(), after.clone());
    }

    for (id, new_ns, new_node) in &moved_structs {
        let after = points_after
            .struct_types
            .iter()
            .find(|item| item.id == *id)
            .with_context(|| format!("找不到结构类型 {id} 的新配置"))?;
        let encoding = ua::NodeId::string(*new_ns, &format!("{id}__Encoding_DefaultBinary"));
        let (description, names, kinds) =
            struct_type_description(*new_ns, id, new_node, &encoding, after, &layout.enum_nodes)?;
        let custom_type = server
            .register_data_type_description(new_node, &ua::ExtensionObject::new(&description))
            .with_context(|| format!("迁移结构类型 {id} 的自定义类型失败"))?;
        layout.struct_types.insert(
            id.clone(),
            (
                *new_ns,
                new_node.clone(),
                StructureSpec {
                    data_type: custom_type,
                    names,
                    kinds,
                },
            ),
        );
        layout.struct_configs.insert(id.clone(), after.clone());
    }

    for (id, before) in &dependent_structs {
        let Some((ns, node_id, _)) = layout.struct_types.get(id).cloned() else {
            continue;
        };
        let encoding = ua::NodeId::string(ns, &format!("{id}__Encoding_DefaultBinary"));
        let (description, names, kinds) =
            struct_type_description(ns, id, &node_id, &encoding, before, &layout.enum_nodes)?;
        let custom_type = server
            .add_data_type_version(&ua::ExtensionObject::new(&description))
            .with_context(|| format!("刷新结构类型 {id} 对迁移枚举的引用失败"))?;
        let after = points_after.struct_types.iter().find(|item| item.id == *id);
        layout.struct_types.insert(
            id.clone(),
            (
                ns,
                node_id,
                StructureSpec {
                    data_type: custom_type,
                    names,
                    kinds,
                },
            ),
        );
        if let Some(after) = after {
            layout.struct_configs.insert(id.clone(), after.clone());
        }
    }

    // ObjectType/VariableType 的成员声明与实例成员由后续刷新逻辑原位更新 DataType 与值；
    // 仅 VariableType 根节点的 DataType 属性无法在线改写，需要保留引用重建节点本体。
    for variable_type in &points_after.variable_types {
        let root_custom_moved = match variable_type.data_type {
            Some(PointDataType::Enum) => variable_type
                .enum_type
                .as_deref()
                .is_some_and(|id| moved_enum_ids.contains(id)),
            Some(PointDataType::Structure) => variable_type
                .struct_type
                .as_deref()
                .is_some_and(|id| moved_struct_ids.contains(id)),
            _ => false,
        };
        if root_custom_moved {
            rebuild_variable_type_node(server, layout, points_after, variable_type)?;
        }
    }

    for point in &points_after.points {
        if !relocated_points.contains(&point.id) {
            continue;
        }
        if !point_node_registered(layout, points_after, point) {
            continue;
        }
        let Some(ns) = resolve_node_namespace(
            point.namespace.as_deref(),
            &layout.primary,
            &layout.namespace_uris,
            &layout.ns_list,
        ) else {
            continue;
        };
        update_point_data_type_reference(
            server,
            layout,
            point,
            ns,
            point_store,
            write_stats,
            write_back,
            history,
            None,
        )
        .with_context(|| format!("刷新迁移点位 {} 的数据源失败", point.id))?;
        if let Some(authorization) = authorization {
            if let Some(old_node) = old_point_nodes.get(&point.id) {
                authorization.unregister_point(old_node);
            }
            authorization.register_point(ua::NodeId::string(ns, &point.id), point);
        }
    }

    Ok(NamespaceRelocation {
        old_enum_types,
        custom_type_nodes_moved: !moved_enum_ids.is_empty() || !moved_struct_ids.is_empty(),
    })
}

/// 命名空间迁移后刷新类型声明与实例成员节点的 DataType 属性；枚举成员值先从旧自定义枚举类型
/// 重新编码为新类型，结构成员值由 `refresh_structure_member_values` 提前完成迁移。
pub(crate) fn refresh_custom_type_member_data_types(
    server: &Server,
    layout: &NodeLayout,
    points_after: &PointsConfig,
    old_enum_types: &HashMap<String, CustomDataType>,
) -> Result<()> {
    let resolver = layout_member_resolver(layout);
    let refreshed = |server: &Server,
                     owner_node_id: &ua::NodeId,
                     ns: u16,
                     members: &[comm_points::TypeMemberConfig]|
     -> Result<()> {
        let children = aggregate_children_by_name(server, owner_node_id)?;
        for member in members {
            if !matches!(
                member.data_type,
                PointDataType::Enum | PointDataType::Structure
            ) {
                continue;
            }
            let Some(child) = children.get(&member.browse_name) else {
                continue;
            };
            let expected = resolver.data_type(ns, member)?;
            if server.read_data_type(child)? == expected {
                continue;
            }
            if member.data_type == PointDataType::Enum
                && let Some(enum_id) = member.enum_type.as_deref()
                && old_enum_types.contains_key(enum_id)
                && let Some((_, _, new_enum)) = layout.enum_nodes.get(enum_id)
                && let Ok(variant) = server.read_value(child)
                && let Some(raw) = CustomDataType::enum_i32_scalar(&variant)
            {
                server
                    .set_internal_value_unchecked(child, &new_enum.int32_variant(raw))
                    .with_context(|| format!("重编码成员 {} 的枚举值失败", member.browse_name))?;
            }
            server
                .write_data_type(child, &expected)
                .with_context(|| format!("刷新成员 {} 的 DataType 失败", member.browse_name))?;
        }
        Ok(())
    };

    for object_type in &points_after.object_types {
        if let Some((ns, node_id)) = layout.object_types.get(&object_type.id) {
            refreshed(server, node_id, *ns, &object_type.members)?;
        }
    }
    for variable_type in &points_after.variable_types {
        if let Some((ns, node_id)) = layout.variable_types.get(&variable_type.id) {
            refreshed(server, node_id, *ns, &variable_type.members)?;
        }
    }
    for object in &points_after.objects {
        if let Some((ns, node_id)) = layout.objects.get(&object.id) {
            let members =
                collect_object_type_members(points_after, object.type_definition.as_deref());
            refreshed(server, node_id, *ns, &members)?;
        }
    }
    for point in &points_after.points {
        if !point_node_registered(layout, points_after, point) {
            continue;
        }
        let Some(ns) = resolve_node_namespace(
            point.namespace.as_deref(),
            &layout.primary,
            &layout.namespace_uris,
            &layout.ns_list,
        ) else {
            continue;
        };
        let members = collect_variable_type_members(points_after, point.type_definition.as_deref());
        if members.is_empty() {
            continue;
        }
        let node_id = ua::NodeId::string(ns, &point.id);
        refreshed(server, &node_id, ns, &members)?;
    }
    Ok(())
}
