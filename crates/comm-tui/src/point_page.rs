//! Point page：全屏点位查看/编辑页。
//!
//! 查看页按「运行时 → 配置身份/标签 → 权限 → 模拟 → 限值 → 历史 → Modbus →
//! 结构字段」分区展示；Server TUI 启动时通过 [`App::attach_points_config`] 加载
//! 原始 `points.toml`（不展开结构体），因此页面上的标记 `*` 字段可选中后回车编辑，
//! 写回走 [`comm_points::update_point_field`]（保留注释、校验、`.bak` 备份、原子写）。
//! Client TUI 没有本地点位配置，只展示运行时与 UA 元数据，字段全部只读。
//!
//! 边界：TUI 只做字段级编辑（低风险、可逆的调参）；点位的新增/删除属于工程操作，
//! 走直接编辑 `points.toml` + 重启服务端生效，不在监控界面提供入口
//! （`comm_points::add_double_point` / `delete_point` 保留为库函数供测试/脚本使用）。

use crate::state::{App, Entry};
use crate::view::visible_window;
use comm_opcua::client::{NodeRef, PointMetadata, StructFieldKind, StructFieldMeta};
use comm_points::{
    DEFAULT_SIMULATION_INTERVAL_MS, DEFAULT_SIMULATION_MAX, DEFAULT_SIMULATION_MIN,
    DEFAULT_SIMULATION_STEP, EngineeringRange, LimitsConfig, PointAccess, PointConfig,
    PointDataType, PointField, PointIoType, PointKind, PointsConfig, WriteLimits,
};
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Clear, Paragraph},
};
use std::{
    fs,
    path::PathBuf,
    time::{Instant, SystemTime},
};

/// Server TUI 加载的原始点位配置快照（未展开结构体）。
#[derive(Clone)]
pub struct PointsConfigSnapshot {
    pub path: PathBuf,
    pub config: PointsConfig,
    /// 上次读取到的文件修改时间，用于检测外部编辑变化。
    pub modified: Option<SystemTime>,
}

/// Point page 底部提示（保存成功或操作提示）。
#[derive(Clone, Debug)]
pub struct PageNotice {
    pub text: String,
    pub error: bool,
}

/// Point page 的输入态：正在编辑哪个字段、当前文本与校验错误。
#[derive(Clone, Debug)]
pub struct PointEditState {
    pub field: PointFieldKey,
    pub label: String,
    pub text: String,
    pub hint: String,
    pub error: Option<String>,
}

/// Point page 覆盖层状态；打开时对选中节点做快照。
#[derive(Clone, Default)]
pub struct PointPageState {
    pub open: bool,
    pub entry: Option<Entry>,
    /// 实时值在 `App::values` 里的键（随浏览根变化的兜底名）。
    pub value_key: String,
    pub selected: usize,
    pub editing: Option<PointEditState>,
    pub message: Option<PageNotice>,
}

/// Point page 上可编辑的字段标识。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointFieldKey {
    DisplayName,
    Description,
    EngineeringUnit,
    EngineeringUnitId,
    PointKind,
    IoType,
    Access,
    ReadRoles,
    WriteRoles,
    History,
    SampleIntervalMs,
    Deadband,
    /// 工程量程（`[points.engineering_range]`）。
    EngineeringRange,
    /// 外部写入限制（`[points.write_limits]`）。
    WriteLimits,
    /// 旧版 `[points.limits]`（已弃用，保留编辑能力）。
    Limits,
    SimulationEnabled,
    SimulationIntervalMs,
    SimulationStep,
    SimulationMin,
    SimulationMax,
}

/// Point page 的一行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointPageRow {
    pub section: &'static str,
    pub label: String,
    pub value: String,
    /// `Some` 表示该行是 Server TUI 可编辑字段。
    pub field: Option<PointFieldKey>,
}

fn read_only(
    section: &'static str,
    label: impl Into<String>,
    value: impl Into<String>,
) -> PointPageRow {
    PointPageRow {
        section,
        label: label.into(),
        value: value.into(),
        field: None,
    }
}

fn editable(
    section: &'static str,
    label: impl Into<String>,
    value: impl Into<String>,
    field: PointFieldKey,
) -> PointPageRow {
    PointPageRow {
        section,
        label: label.into(),
        value: value.into(),
        field: Some(field),
    }
}

/// 从选中节点的字符串 NodeId 取出配置 ID（与 `points.toml` 的 `id` 对齐）。
pub fn point_id_from_node(node_id: &NodeRef) -> Option<String> {
    let raw = node_id.as_string_id()?;
    let text = raw.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// 按选中节点查原始点位配置（结构体父条目也能查到；展开出的子点位查不到）。
pub fn point_for_entry<'a>(app: &'a App, entry: &Entry) -> Option<&'a PointConfig> {
    let id = point_id_from_node(&entry.node_id)?;
    let snapshot = app.points_config.as_ref()?;
    snapshot.config.points.iter().find(|point| point.id == id)
}

fn format_seconds(now: Instant, updated_at: Instant) -> String {
    format!("{:.1}s ago", now.duration_since(updated_at).as_secs_f32())
}

fn format_source_time(source_time: Option<SystemTime>) -> String {
    let Some(time) = source_time else {
        return "-".into();
    };
    match SystemTime::now().duration_since(time) {
        Ok(elapsed) => format!("{:.1}s ago", elapsed.as_secs_f32()),
        Err(_) => "clock skew".into(),
    }
}

fn format_toml_value(value: Option<&toml::Value>) -> String {
    match value {
        Some(value) => match value {
            toml::Value::String(text) => text.clone(),
            other => other.to_string(),
        },
        None => "-".into(),
    }
}

fn format_roles(roles: Option<&Vec<String>>) -> String {
    match roles {
        Some(roles) if !roles.is_empty() => roles.join(", "),
        _ => "(any logged-in)".into(),
    }
}

fn data_type_label(data_type: PointDataType) -> String {
    match data_type {
        PointDataType::Boolean => "boolean".into(),
        PointDataType::Int32 => "int32".into(),
        PointDataType::Int64 => "int64".into(),
        PointDataType::Double => "double".into(),
        PointDataType::String => "string".into(),
        PointDataType::DoubleArray => "double_array".into(),
        PointDataType::Int32Array => "int32_array".into(),
        PointDataType::Struct => "struct".into(),
        PointDataType::Enum => "enum".into(),
        PointDataType::Structure => "structure".into(),
    }
}

fn struct_field_value(field: &StructFieldMeta) -> String {
    let kind = match field.kind {
        StructFieldKind::Boolean => "boolean",
        StructFieldKind::Int32 => "int32",
        StructFieldKind::Int64 => "int64",
        StructFieldKind::Double => "double",
        StructFieldKind::String => "string",
        StructFieldKind::DoubleArray => "double_array",
        StructFieldKind::Int32Array => "int32_array",
        StructFieldKind::Enum => "enum",
        StructFieldKind::Structure => "structure",
        StructFieldKind::StructureArray => "structure_array",
    };
    if field.optional {
        return format!("{kind} (optional)");
    }
    if field.enum_values.is_empty() {
        kind.into()
    } else {
        let labels = field
            .enum_values
            .iter()
            .map(|entry| format!("{}={}", entry.label, entry.value))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{kind} [{labels}]")
    }
}

fn metadata_rows(rows: &mut Vec<PointPageRow>, metadata: &PointMetadata) {
    rows.push(read_only(
        "Metadata",
        "Point kind",
        metadata.point_kind.as_deref().unwrap_or("-"),
    ));
    rows.push(read_only(
        "Metadata",
        "Io type",
        metadata.io_type.as_deref().unwrap_or("-"),
    ));
    rows.push(read_only(
        "Metadata",
        "Unit",
        metadata.engineering_unit.as_deref().unwrap_or("-"),
    ));
    rows.push(read_only(
        "Metadata",
        "Unit ID",
        metadata
            .engineering_unit_id
            .map_or_else(|| "-".into(), |id| id.to_string()),
    ));
    rows.push(read_only(
        "Metadata",
        "Description",
        metadata.description.as_deref().unwrap_or("-"),
    ));
    rows.push(read_only(
        "Metadata",
        "Stale after",
        metadata
            .stale_after_ms
            .map_or_else(|| "-".into(), |ms| format!("{ms} ms")),
    ));
    if let Some(values) = &metadata.enum_values {
        let labels = values
            .iter()
            .map(|entry| format!("{}={}", entry.label, entry.value))
            .collect::<Vec<_>>()
            .join(", ");
        rows.push(read_only("Metadata", "Enum values", labels));
    }
}

/// 生成 Point page 当前要显示的全部行。
pub fn build_rows(app: &App, entry: &Entry, value_key: &str, now: Instant) -> Vec<PointPageRow> {
    let mut rows = Vec::new();
    let live = app.values.get(value_key);

    rows.push(read_only(
        "Runtime",
        "Value",
        entry.metadata.format_value(
            live.and_then(|value| value.value.as_deref())
                .unwrap_or("--"),
        ),
    ));
    let policy = app.freshness_for_entry(entry);
    rows.push(read_only(
        "Runtime",
        "Quality",
        live.map(|value| format!("{:?}", value.reported_quality(now, policy)))
            .unwrap_or_else(|| "-".into()),
    ));
    rows.push(read_only(
        "Runtime",
        "Updated",
        live.map(|value| format_seconds(now, value.updated_at))
            .unwrap_or_else(|| "-".into()),
    ));
    rows.push(read_only(
        "Runtime",
        "Source",
        format_source_time(live.and_then(|value| value.source_time)),
    ));
    rows.push(read_only("Runtime", "Node", format!("{:?}", entry.node_id)));
    rows.push(read_only("Runtime", "Type", entry.data_type.clone()));
    rows.push(read_only(
        "Runtime",
        "Access",
        if entry.writable { "RW" } else { "R" },
    ));
    rows.push(read_only(
        "Runtime",
        "Namespace",
        entry.metadata.namespace_index.to_string(),
    ));

    match point_for_entry(app, entry) {
        Some(point) => {
            rows.push(read_only("Config", "ID", point.id.clone()));
            rows.push(read_only("Config", "Parent", point.parent.clone()));
            rows.push(read_only(
                "Config",
                "Namespace URI",
                point.namespace.as_deref().unwrap_or("(primary)"),
            ));
            rows.push(read_only(
                "Config",
                "Data type",
                data_type_label(point.data_type),
            ));
            rows.push(read_only(
                "Config",
                "Type definition",
                point.type_definition.as_deref().unwrap_or("(default)"),
            ));
            rows.push(read_only(
                "Config",
                "Initial value",
                format_toml_value(point.initial_value.as_ref()),
            ));
            if let Some(enum_type) = point.enum_type.as_deref() {
                rows.push(read_only("Config", "Enum type", enum_type));
            }
            if let Some(values) = &entry.metadata.enum_values {
                let labels = values
                    .iter()
                    .map(|value| format!("{}={}", value.label, value.value))
                    .collect::<Vec<_>>()
                    .join(", ");
                rows.push(read_only("Config", "Enum values", labels));
            }
            if let Some(struct_type) = point.struct_type.as_deref() {
                rows.push(read_only("Config", "Struct type", struct_type));
            }

            rows.push(editable(
                "Labels",
                "Display name",
                point.display_name.clone(),
                PointFieldKey::DisplayName,
            ));
            rows.push(read_only(
                "Labels",
                "Browse name",
                point.browse_name.clone(),
            ));
            rows.push(editable(
                "Labels",
                "Description",
                point.description.as_deref().unwrap_or("-"),
                PointFieldKey::Description,
            ));
            rows.push(editable(
                "Labels",
                "Point kind",
                format!(
                    "{} ({})",
                    point.point_kind.label(),
                    point.point_kind.label_zh()
                ),
                PointFieldKey::PointKind,
            ));
            rows.push(editable(
                "Labels",
                "Io type",
                point.io_type.map_or_else(
                    || "-".into(),
                    |io_type| format!("{} ({})", io_type.label(), io_type.label_zh()),
                ),
                PointFieldKey::IoType,
            ));
            rows.push(editable(
                "Labels",
                "Unit",
                point.engineering_unit.as_deref().unwrap_or("-"),
                PointFieldKey::EngineeringUnit,
            ));
            rows.push(editable(
                "Labels",
                "Unit ID",
                point
                    .engineering_unit_id
                    .map_or_else(|| "-".into(), |id| id.to_string()),
                PointFieldKey::EngineeringUnitId,
            ));

            rows.push(editable(
                "Authorization",
                "Access",
                match point.access {
                    PointAccess::ReadOnly => "read_only",
                    PointAccess::ReadWrite => "read_write",
                },
                PointFieldKey::Access,
            ));
            rows.push(editable(
                "Authorization",
                "Read roles",
                format_roles(point.read_roles.as_ref()),
                PointFieldKey::ReadRoles,
            ));
            rows.push(editable(
                "Authorization",
                "Write roles",
                format_roles(point.write_roles.as_ref()),
                PointFieldKey::WriteRoles,
            ));

            match &point.simulation {
                Some(simulation) => {
                    rows.push(editable(
                        "Simulation",
                        "Enabled",
                        simulation.enabled.to_string(),
                        PointFieldKey::SimulationEnabled,
                    ));
                    rows.push(editable(
                        "Simulation",
                        "Interval ms",
                        simulation.interval_ms.to_string(),
                        PointFieldKey::SimulationIntervalMs,
                    ));
                    rows.push(read_only(
                        "Simulation",
                        "Mode",
                        match simulation.mode {
                            comm_points::SimulationMode::Increment => "increment",
                        },
                    ));
                    rows.push(editable(
                        "Simulation",
                        "Step",
                        simulation.step.to_string(),
                        PointFieldKey::SimulationStep,
                    ));
                    rows.push(editable(
                        "Simulation",
                        "Min",
                        simulation.min.to_string(),
                        PointFieldKey::SimulationMin,
                    ));
                    rows.push(editable(
                        "Simulation",
                        "Max",
                        simulation.max.to_string(),
                        PointFieldKey::SimulationMax,
                    ));
                }
                None => {
                    if point.data_type == PointDataType::Double {
                        rows.push(read_only(
                            "Simulation",
                            "Simulation",
                            "(not configured — 编辑任一字段将按默认值创建)",
                        ));
                        rows.push(editable(
                            "Simulation",
                            "Enabled",
                            "true (default)",
                            PointFieldKey::SimulationEnabled,
                        ));
                        rows.push(editable(
                            "Simulation",
                            "Interval ms",
                            format!("{DEFAULT_SIMULATION_INTERVAL_MS} (default)"),
                            PointFieldKey::SimulationIntervalMs,
                        ));
                        rows.push(read_only("Simulation", "Mode", "increment (default)"));
                        rows.push(editable(
                            "Simulation",
                            "Step",
                            format!("{DEFAULT_SIMULATION_STEP} (default)"),
                            PointFieldKey::SimulationStep,
                        ));
                        rows.push(editable(
                            "Simulation",
                            "Min",
                            format!("{DEFAULT_SIMULATION_MIN} (default)"),
                            PointFieldKey::SimulationMin,
                        ));
                        rows.push(editable(
                            "Simulation",
                            "Max",
                            format!("{DEFAULT_SIMULATION_MAX} (default)"),
                            PointFieldKey::SimulationMax,
                        ));
                    } else {
                        rows.push(read_only("Simulation", "Simulation", "(not configured)"));
                    }
                }
            }

            // 工程量程（EU Range）与写入限制分离展示；仅数值标量（Double/Int32/Int64）适用。
            if point.data_type.is_numeric_scalar() {
                let range_value = point.effective_engineering_range().map_or_else(
                    || "(none)".into(),
                    |range| format!("{} .. {}", range.low, range.high),
                );
                rows.push(editable(
                    "Ranges",
                    "Engineering range",
                    range_value,
                    PointFieldKey::EngineeringRange,
                ));
                let write_limits_value = point
                    .write_limits
                    .map(|limits| (limits.min, limits.max))
                    .or_else(|| point.limits.map(|limits| (limits.min, limits.max)))
                    .map_or_else(|| "(none)".into(), |(min, max)| format!("{min} .. {max}"));
                rows.push(editable(
                    "Ranges",
                    "Write limits",
                    write_limits_value,
                    PointFieldKey::WriteLimits,
                ));
                if let Some(limits) = point.limits {
                    rows.push(editable(
                        "Limits",
                        "Limits",
                        format!("{} .. {}", limits.min, limits.max),
                        PointFieldKey::Limits,
                    ));
                }
            } else {
                rows.push(read_only("Ranges", "Engineering range", "(not applicable)"));
                rows.push(read_only("Ranges", "Write limits", "(not applicable)"));
                if let Some(limits) = point.limits {
                    rows.push(read_only(
                        "Limits",
                        "Limits",
                        format!("{} .. {}", limits.min, limits.max),
                    ));
                }
            }

            rows.push(editable(
                "History",
                "History",
                point.history.to_string(),
                PointFieldKey::History,
            ));
            rows.push(editable(
                "History",
                "Sample interval",
                point
                    .sample_interval_ms
                    .map_or_else(|| "(inherit)".into(), |ms| format!("{ms} ms")),
                PointFieldKey::SampleIntervalMs,
            ));
            rows.push(editable(
                "History",
                "Deadband",
                point
                    .deadband
                    .map_or_else(|| "(none)".into(), |value| value.to_string()),
                PointFieldKey::Deadband,
            ));

            match &point.modbus {
                Some(modbus) => {
                    rows.push(read_only(
                        "Modbus",
                        "Register",
                        format!("{:?}", modbus.register).to_ascii_lowercase(),
                    ));
                    rows.push(read_only(
                        "Modbus",
                        "Unit ID",
                        modbus
                            .unit_id
                            .map_or_else(|| "(connection)".into(), |id| id.to_string()),
                    ));
                    rows.push(read_only("Modbus", "Address", modbus.address.to_string()));
                    rows.push(read_only(
                        "Modbus",
                        "Raw",
                        modbus
                            .raw
                            .map_or_else(|| "(auto)".into(), |raw| raw.as_str().to_owned()),
                    ));
                    rows.push(read_only(
                        "Modbus",
                        "Scale",
                        modbus
                            .scale
                            .map_or_else(|| "(1)".into(), |scale| scale.to_string()),
                    ));
                    rows.push(read_only(
                        "Modbus",
                        "Offset",
                        modbus
                            .offset
                            .map_or_else(|| "(0)".into(), |offset| offset.to_string()),
                    ));
                    rows.push(read_only(
                        "Modbus",
                        "Word order",
                        format!("{:?}", modbus.word_order).to_ascii_lowercase(),
                    ));
                }
                None => rows.push(read_only("Modbus", "Modbus", "(not configured)")),
            }
        }
        None => {
            metadata_rows(&mut rows, &entry.metadata);
            rows.push(read_only(
                "Config",
                "Config",
                if app.points_config.is_some() {
                    "(no points.toml entry for this node)"
                } else {
                    "(read-only: started without Server TUI points config)"
                },
            ));
        }
    }

    if let Some(schema) = &entry.metadata.struct_schema {
        for field in &schema.fields {
            rows.push(read_only(
                "Structure",
                field.name.clone(),
                struct_field_value(field),
            ));
        }
    }

    rows
}

/// 编辑框打开时的初始文本。
pub fn field_prefill(point: &PointConfig, field: PointFieldKey) -> String {
    match field {
        PointFieldKey::DisplayName => point.display_name.clone(),
        PointFieldKey::Description => point.description.clone().unwrap_or_default(),
        PointFieldKey::EngineeringUnit => point.engineering_unit.clone().unwrap_or_default(),
        PointFieldKey::EngineeringUnitId => point
            .engineering_unit_id
            .map_or_else(String::new, |id| id.to_string()),
        PointFieldKey::PointKind => match point.point_kind {
            PointKind::Telemetry => "telemetry",
            PointKind::Setpoint => "setpoint",
            PointKind::Status => "status",
            PointKind::Command => "command",
        }
        .into(),
        PointFieldKey::IoType => point.io_type.map_or_else(String::new, |io_type| {
            match io_type {
                PointIoType::Ai => "ai",
                PointIoType::Ao => "ao",
                PointIoType::Di => "di",
                PointIoType::Do => "do",
            }
            .into()
        }),
        PointFieldKey::Access => match point.access {
            PointAccess::ReadOnly => "read_only",
            PointAccess::ReadWrite => "read_write",
        }
        .into(),
        PointFieldKey::ReadRoles => point.read_roles.clone().unwrap_or_default().join(", "),
        PointFieldKey::WriteRoles => point.write_roles.clone().unwrap_or_default().join(", "),
        PointFieldKey::History => point.history.to_string(),
        PointFieldKey::SampleIntervalMs => point
            .sample_interval_ms
            .map_or_else(String::new, |ms| ms.to_string()),
        PointFieldKey::Deadband => point
            .deadband
            .map_or_else(String::new, |value| value.to_string()),
        PointFieldKey::EngineeringRange => point.engineering_range.map_or_else(
            || {
                point.limits.map_or_else(String::new, |limits| {
                    format!("{}, {}", limits.min, limits.max)
                })
            },
            |range| format!("{}, {}", range.low, range.high),
        ),
        PointFieldKey::WriteLimits => point.write_limits.map_or_else(
            || {
                point.limits.map_or_else(String::new, |limits| {
                    format!("{}, {}", limits.min, limits.max)
                })
            },
            |limits| format!("{}, {}", limits.min, limits.max),
        ),
        PointFieldKey::Limits => point.limits.map_or_else(String::new, |limits| {
            format!("{}, {}", limits.min, limits.max)
        }),
        PointFieldKey::SimulationEnabled => point
            .simulation
            .as_ref()
            .map_or_else(|| "true".into(), |sim| sim.enabled.to_string()),
        PointFieldKey::SimulationIntervalMs => point.simulation.as_ref().map_or_else(
            || DEFAULT_SIMULATION_INTERVAL_MS.to_string(),
            |sim| sim.interval_ms.to_string(),
        ),
        PointFieldKey::SimulationStep => point.simulation.as_ref().map_or_else(
            || DEFAULT_SIMULATION_STEP.to_string(),
            |sim| sim.step.to_string(),
        ),
        PointFieldKey::SimulationMin => point.simulation.as_ref().map_or_else(
            || DEFAULT_SIMULATION_MIN.to_string(),
            |sim| sim.min.to_string(),
        ),
        PointFieldKey::SimulationMax => point.simulation.as_ref().map_or_else(
            || DEFAULT_SIMULATION_MAX.to_string(),
            |sim| sim.max.to_string(),
        ),
    }
}

/// 编辑框下方的输入提示。
pub const fn field_hint(field: PointFieldKey) -> &'static str {
    match field {
        PointFieldKey::DisplayName => "非空文本，回车保存，Esc 取消",
        PointFieldKey::Description => "文本；留空删除字段",
        PointFieldKey::EngineeringUnit => "文本（如 °C、bar）；留空删除字段",
        PointFieldKey::EngineeringUnitId => "非负整数（UNECE 码）；留空删除字段",
        PointFieldKey::PointKind => "telemetry / setpoint / status / command",
        PointFieldKey::IoType => "ai / ao / di / do；留空删除字段",
        PointFieldKey::Access => "read_only / read_write",
        PointFieldKey::ReadRoles => {
            "逗号分隔角色（须在服务端 security.users 中配置）；留空 = 所有已登录用户"
        }
        PointFieldKey::WriteRoles => {
            "逗号分隔角色（须在服务端 security.users 中配置）；留空 = 所有已登录用户"
        }
        PointFieldKey::History => "true / false",
        PointFieldKey::SampleIntervalMs => "毫秒整数，> 0；留空继承全局 [history]",
        PointFieldKey::Deadband => "非负数值；留空不启用",
        PointFieldKey::EngineeringRange => "low, high（如 0, 200）；留空删除工程量程",
        PointFieldKey::WriteLimits => "min, max（如 0, 150）；留空删除写入限制",
        PointFieldKey::Limits => "min, max；留空删除 limits（已弃用，编辑新字段会自动迁移）",
        PointFieldKey::SimulationEnabled => "true / false",
        PointFieldKey::SimulationIntervalMs => "毫秒整数，> 0",
        PointFieldKey::SimulationStep => "浮点数，> 0",
        PointFieldKey::SimulationMin => "浮点数，需小于 Max",
        PointFieldKey::SimulationMax => "浮点数，需大于 Min",
    }
}

fn parse_bool(text: &str) -> Result<bool, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "true" | "t" | "1" | "yes" | "y" | "on" | "是" => Ok(true),
        "false" | "f" | "0" | "no" | "n" | "off" | "否" => Ok(false),
        other => Err(format!("无法识别布尔值: {other}（可用 true/false）")),
    }
}

fn parse_optional_f64(text: &str, label: &str) -> Result<Option<f64>, String> {
    let text = text.trim();
    if text.is_empty() || matches!(text.to_ascii_lowercase().as_str(), "-" | "none" | "null") {
        return Ok(None);
    }
    let value = text
        .parse::<f64>()
        .map_err(|_| format!("{label} 不是合法数值: {text}"))?;
    if !value.is_finite() {
        return Err(format!("{label} 必须是有限数值"));
    }
    Ok(Some(value))
}

fn parse_f64(text: &str, label: &str) -> Result<f64, String> {
    parse_optional_f64(text, label)?.ok_or_else(|| format!("{label} 不能为空"))
}

fn parse_roles(text: &str, label: &str) -> Result<Option<Vec<String>>, String> {
    let mut roles: Vec<String> = Vec::new();
    for part in text.split([',', '，', ';', '；']) {
        let role = part.trim();
        if role.is_empty() {
            continue;
        }
        if roles.iter().any(|existing| existing == role) {
            return Err(format!("{label} 角色重复: {role}"));
        }
        roles.push(role.to_owned());
    }
    Ok((!roles.is_empty()).then_some(roles))
}

/// 解析 "a, b" / "a..b" / "a ~ b" 形式的数值上下限；空值或 `-`/`none` 返回 `Ok(None)`。
fn parse_pair(
    text: &str,
    field: &str,
    low_label: &str,
    high_label: &str,
) -> Result<Option<(f64, f64)>, String> {
    if text.is_empty() || matches!(text.to_ascii_lowercase().as_str(), "-" | "none" | "null") {
        return Ok(None);
    }
    let normalized = text.replace("..", ",").replace('~', ",");
    let parts: Vec<&str> = normalized
        .split([',', '，', ' ', '\t'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() != 2 {
        return Err(format!("{field} 需要两个数值：{low_label}, {high_label}"));
    }
    let low = parts[0]
        .parse::<f64>()
        .map_err(|_| format!("{field}.{low_label} 不是合法数值: {}", parts[0]))?;
    let high = parts[1]
        .parse::<f64>()
        .map_err(|_| format!("{field}.{high_label} 不是合法数值: {}", parts[1]))?;
    if !low.is_finite() || !high.is_finite() {
        return Err(format!("{field} 必须是有限数值"));
    }
    if low > high {
        return Err(format!("{field}.{low_label} 不能大于 {field}.{high_label}"));
    }
    Ok(Some((low, high)))
}

/// 把编辑框文本解析成写回字段；失败时返回给用户看的校验消息。
pub fn parse_field_input(
    point: &PointConfig,
    field: PointFieldKey,
    text: &str,
) -> Result<PointField, String> {
    let trimmed = text.trim();
    match field {
        PointFieldKey::DisplayName => {
            if trimmed.is_empty() {
                return Err("display_name 不能为空".into());
            }
            Ok(PointField::DisplayName(trimmed.to_owned()))
        }
        PointFieldKey::Description => Ok(PointField::Description(
            (!trimmed.is_empty()).then(|| trimmed.to_owned()),
        )),
        PointFieldKey::EngineeringUnit => Ok(PointField::EngineeringUnit(
            (!trimmed.is_empty()).then(|| trimmed.to_owned()),
        )),
        PointFieldKey::EngineeringUnitId => {
            if trimmed.is_empty() || trimmed == "-" {
                return Ok(PointField::EngineeringUnitId(None));
            }
            let id = trimmed
                .parse::<i32>()
                .map_err(|_| format!("Unit ID 不是合法整数: {trimmed}"))?;
            if id < 0 {
                return Err("Unit ID 不能为负数".into());
            }
            Ok(PointField::EngineeringUnitId(Some(id)))
        }
        PointFieldKey::PointKind => {
            let kind = match trimmed.to_ascii_lowercase().as_str() {
                "telemetry" | "遥测" => PointKind::Telemetry,
                "setpoint" | "设定值" => PointKind::Setpoint,
                "status" | "状态" => PointKind::Status,
                "command" | "指令" => PointKind::Command,
                _ => {
                    return Err("point_kind 只能是 telemetry / setpoint / status / command".into());
                }
            };
            Ok(PointField::PointKind(kind))
        }
        PointFieldKey::IoType => {
            if trimmed.is_empty() || trimmed == "-" {
                return Ok(PointField::IoType(None));
            }
            let io_type = match trimmed.to_ascii_lowercase().as_str() {
                "ai" | "模拟量输入" => PointIoType::Ai,
                "ao" | "模拟量输出" => PointIoType::Ao,
                "di" | "开关量输入" => PointIoType::Di,
                "do" | "开关量输出" => PointIoType::Do,
                _ => return Err("io_type 只能是 ai / ao / di / do".into()),
            };
            Ok(PointField::IoType(Some(io_type)))
        }
        PointFieldKey::Access => {
            let access = match trimmed.to_ascii_lowercase().as_str() {
                "read_only" | "readonly" | "ro" | "r" => PointAccess::ReadOnly,
                "read_write" | "readwrite" | "rw" | "w" => PointAccess::ReadWrite,
                _ => return Err("access 只能是 read_only / read_write".into()),
            };
            Ok(PointField::Access(access))
        }
        PointFieldKey::ReadRoles => Ok(PointField::ReadRoles(parse_roles(trimmed, "read_roles")?)),
        PointFieldKey::WriteRoles => {
            Ok(PointField::WriteRoles(parse_roles(trimmed, "write_roles")?))
        }
        PointFieldKey::History => Ok(PointField::History(parse_bool(trimmed)?)),
        PointFieldKey::SampleIntervalMs => {
            if trimmed.is_empty()
                || matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "-" | "none" | "inherit"
                )
            {
                return Ok(PointField::SampleIntervalMs(None));
            }
            let value = trimmed
                .parse::<u64>()
                .map_err(|_| format!("Sample interval 不是合法整数: {trimmed}"))?;
            if value == 0 {
                return Err("sample_interval_ms 必须大于 0".into());
            }
            Ok(PointField::SampleIntervalMs(Some(value)))
        }
        PointFieldKey::Deadband => {
            let value = parse_optional_f64(trimmed, "deadband")?;
            if value.is_some_and(|value| value < 0.0) {
                return Err("deadband 必须是非负数值".into());
            }
            Ok(PointField::Deadband(value))
        }
        PointFieldKey::EngineeringRange => {
            let Some((low, high)) = parse_pair(trimmed, "engineering_range", "low", "high")? else {
                return Ok(PointField::EngineeringRange(None));
            };
            Ok(PointField::EngineeringRange(Some(EngineeringRange::new(
                low, high,
            ))))
        }
        PointFieldKey::WriteLimits => {
            let Some((min, max)) = parse_pair(trimmed, "write_limits", "min", "max")? else {
                return Ok(PointField::WriteLimits(None));
            };
            Ok(PointField::WriteLimits(Some(WriteLimits::new(min, max))))
        }
        PointFieldKey::Limits => {
            let Some((min, max)) = parse_pair(trimmed, "limits", "min", "max")? else {
                return Ok(PointField::Limits(None));
            };
            Ok(PointField::Limits(Some(LimitsConfig { min, max })))
        }
        PointFieldKey::SimulationEnabled => Ok(PointField::SimulationEnabled(parse_bool(trimmed)?)),
        PointFieldKey::SimulationIntervalMs => {
            let value = trimmed
                .parse::<u64>()
                .map_err(|_| format!("Simulation interval 不是合法整数: {trimmed}"))?;
            if value == 0 {
                return Err("simulation.interval_ms 必须大于 0".into());
            }
            Ok(PointField::SimulationIntervalMs(value))
        }
        PointFieldKey::SimulationStep => {
            let value = parse_f64(trimmed, "simulation.step")?;
            if value <= 0.0 {
                return Err("simulation.step 必须大于 0".into());
            }
            Ok(PointField::SimulationStep(value))
        }
        PointFieldKey::SimulationMin => {
            let value = parse_f64(trimmed, "simulation.min")?;
            let max = point
                .simulation
                .as_ref()
                .map_or(DEFAULT_SIMULATION_MAX, |sim| sim.max);
            if value >= max {
                return Err(format!("simulation.min 必须小于 max ({max})"));
            }
            Ok(PointField::SimulationMin(value))
        }
        PointFieldKey::SimulationMax => {
            let value = parse_f64(trimmed, "simulation.max")?;
            let min = point
                .simulation
                .as_ref()
                .map_or(DEFAULT_SIMULATION_MIN, |sim| sim.min);
            if value <= min {
                return Err(format!("simulation.max 必须大于 min ({min})"));
            }
            Ok(PointField::SimulationMax(value))
        }
    }
}

/// 进入当前选中行的编辑输入态。
pub fn start_edit(app: &mut App) {
    let Some(entry) = app.point_page.entry.clone() else {
        return;
    };
    let rows = build_rows(app, &entry, &app.point_page.value_key, Instant::now());
    let last = rows.len().saturating_sub(1);
    if app.point_page.selected > last {
        app.point_page.selected = last;
    }
    let Some(row) = rows.get(app.point_page.selected) else {
        return;
    };
    let label = row.label.to_owned();
    let Some(field) = row.field else {
        app.point_page.message = Some(PageNotice {
            text: format!("{label} 是只读字段"),
            error: false,
        });
        return;
    };
    if app.points_config.is_none() {
        app.point_page.message = Some(PageNotice {
            text: "未加载 points.toml（仅 Server TUI 支持编辑）".into(),
            error: true,
        });
        return;
    }
    let Some(point) = point_for_entry(app, &entry).cloned() else {
        app.point_page.message = Some(PageNotice {
            text: "当前节点不在 points.toml 中".into(),
            error: true,
        });
        return;
    };
    app.point_page.message = None;
    app.point_page.editing = Some(PointEditState {
        field,
        label,
        text: field_prefill(&point, field),
        hint: field_hint(field).into(),
        error: None,
    });
}

/// 写回成功后用磁盘校验过的配置刷新内存快照。
pub(crate) fn store_snapshot(app: &mut App, path: PathBuf, config: PointsConfig) {
    let modified = fs::metadata(&path).and_then(|meta| meta.modified()).ok();
    app.points_config = Some(PointsConfigSnapshot {
        path,
        config,
        modified,
    });
}

/// 界面用短错误：外层上下文 + 根因，跳过中间重复路径层。
pub(crate) fn concise_error(error: &anyhow::Error) -> String {
    let outer = error.to_string();
    let root = error.root_cause().to_string();
    if root == outer {
        root
    } else {
        format!("{outer}: {root}")
    }
}

/// 提交当前编辑框：解析 → 写回 points.toml → 刷新内存快照；失败时保留输入并显示错误。
pub fn commit_edit(app: &mut App) {
    let Some(editing) = app.point_page.editing.clone() else {
        return;
    };
    let Some(entry) = app.point_page.entry.clone() else {
        return;
    };
    let Some(path) = app
        .points_config
        .as_ref()
        .map(|snapshot| snapshot.path.clone())
    else {
        return;
    };
    let parsed = match point_for_entry(app, &entry) {
        Some(point) => parse_field_input(point, editing.field, &editing.text)
            .map(|field| (point.id.clone(), field)),
        None => Err("当前节点不在 points.toml 中".into()),
    };
    let (point_id, field) = match parsed {
        Ok(parsed) => parsed,
        Err(message) => {
            if let Some(editing) = app.point_page.editing.as_mut() {
                editing.error = Some(message);
            }
            return;
        }
    };

    match comm_points::update_point_field(&path, &point_id, &field) {
        Ok(result) => {
            store_snapshot(app, path, result.config);
            app.point_page.editing = None;
            let notice = if result.changed {
                let history_hot_reload = matches!(
                    &field,
                    PointField::History(_)
                        | PointField::SampleIntervalMs(_)
                        | PointField::Deadband(_)
                );
                if history_hot_reload {
                    format!(
                        "已写回 {}.{}；历史配置约 1 秒内自动热更新",
                        point_id,
                        field.key()
                    )
                } else {
                    format!(
                        "已写回 {}.{}；请重启服务端使该变更生效",
                        point_id,
                        field.key()
                    )
                }
            } else {
                format!("{}.{} 未变化", point_id, field.key())
            };
            app.log(format!("[PointEdit] {notice}"));
            app.point_page.message = Some(PageNotice {
                text: notice,
                error: false,
            });
        }
        Err(error) => {
            let message = concise_error(&error);
            if let Some(editing) = app.point_page.editing.as_mut() {
                editing.error = Some(message.clone());
            }
            app.log(format!(
                "[PointEdit] {point_id}.{} 写回失败: {error:#}",
                field.key()
            ));
        }
    }
}

/// 打开 Point page（对当前选中节点做快照）。
pub fn open_for_selected(app: &mut App) {
    let Some(entry) = app.selected_entry().cloned() else {
        app.log("No node selected");
        return;
    };
    let value_key = app.point_name(&entry).to_owned();
    app.point_page = PointPageState {
        open: true,
        entry: Some(entry),
        value_key,
        selected: 0,
        editing: None,
        message: None,
    };
}

/// 关闭 Point page 并丢弃未提交的输入。
pub fn close(app: &mut App) {
    app.point_page = PointPageState::default();
}

impl App {
    /// 记录点位配置文件路径并加载原始配置快照；失败时记录日志并保持为空。
    pub fn attach_points_config(&mut self, path: PathBuf) {
        match comm_points::load_points_raw(&path) {
            Ok(config) => {
                let modified = fs::metadata(&path).and_then(|meta| meta.modified()).ok();
                self.points_config = Some(PointsConfigSnapshot {
                    path,
                    config,
                    modified,
                });
                self.reset_view_editor_from_snapshot();
                if self.server_monitor {
                    self.sync_active_server_view();
                    self.refresh_server_view_scope();
                }
            }
            Err(error) => {
                self.points_config = None;
                self.log(format!("[PointPage] 无法加载点位配置: {error:#}"));
            }
        }
    }

    /// 外部改动后刷新点位配置快照；未变化时不读盘。
    pub fn refresh_points_config_if_changed(&mut self) {
        let Some(snapshot) = &self.points_config else {
            return;
        };
        let modified = fs::metadata(&snapshot.path)
            .and_then(|meta| meta.modified())
            .ok();
        if modified == snapshot.modified {
            return;
        }
        let path = snapshot.path.clone();
        let old_views = snapshot.config.views.clone();
        let draft_dirty = self.views_dirty();
        match comm_points::load_points_raw(&path) {
            Ok(config) => {
                self.points_config = Some(PointsConfigSnapshot {
                    path,
                    config,
                    modified,
                });
                self.on_external_view_config_change(&old_views, draft_dirty);
                self.log("[PointPage] points.toml 已从磁盘重新加载");
            }
            Err(error) => {
                if let Some(snapshot) = &mut self.points_config {
                    snapshot.modified = modified;
                }
                self.log(format!("[PointPage] points.toml 重新加载失败: {error:#}"));
            }
        }
    }
}

/// Point page 覆盖层绘制：全屏边框 + 分区行 + 底部输入/提示区。
pub fn draw(frame: &mut Frame, app: &App) {
    let Some(entry) = &app.point_page.entry else {
        return;
    };
    let area = frame.area();
    if area.width < 20 || area.height < 5 {
        return;
    }
    let now = Instant::now();
    let rows = build_rows(app, entry, &app.point_page.value_key, now);
    let selected = app.point_page.selected.min(rows.len().saturating_sub(1));

    let title = if app.point_page.editing.is_some() {
        format!(" Point · {} [editing] ", entry.name)
    } else {
        format!(" Point · {} ", entry.name)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(title);
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let footer_height = 2.min(inner.height);
    let body_height = inner.height - footer_height;

    let label_width = rows
        .iter()
        .map(|row| row.label.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(8, 22);

    let mut lines: Vec<(String, Style)> = Vec::new();
    let mut selected_line = 0;
    let mut current_section = "";
    for (index, row) in rows.iter().enumerate() {
        if row.section != current_section {
            current_section = row.section;
            lines.push((
                format!("── {current_section} ──"),
                Style::default().fg(Color::Cyan).bold(),
            ));
        }
        let marker = if index == selected { "▶" } else { " " };
        let edit_mark = if row.field.is_some() { "*" } else { " " };
        let value = if row.value.is_empty() {
            "-"
        } else {
            &row.value
        };
        let mut text = format!(
            " {marker} {edit_mark} {label:<width$}  {value}",
            label = row.label.as_str(),
            width = label_width
        );
        let style = if index == selected {
            let pad = (inner.width as usize).saturating_sub(text.chars().count());
            text.push_str(&" ".repeat(pad));
            selected_line = lines.len();
            Style::default().fg(Color::Black).bg(Color::Cyan)
        } else {
            Style::default()
        };
        lines.push((text, style));
    }
    if lines.is_empty() {
        lines.push(("  (no fields)".into(), Style::default().fg(Color::DarkGray)));
    }

    let (start, end) = visible_window(lines.len(), selected_line, usize::from(body_height));
    let body_lines: Vec<Line> = lines[start..end]
        .iter()
        .map(|(text, style)| Line::styled(text.clone(), *style))
        .collect();
    frame.render_widget(
        Paragraph::new(body_lines),
        Rect::new(inner.x, inner.y, inner.width, body_height),
    );

    let footer_area = Rect::new(inner.x, inner.y + body_height, inner.width, footer_height);
    let mut footer_lines: Vec<Line> = Vec::new();
    if let Some(editing) = &app.point_page.editing {
        footer_lines.push(Line::from(vec![
            Span::styled(
                format!(" Edit {}: ", editing.label),
                Style::default().fg(Color::Cyan).bold(),
            ),
            Span::styled(
                format!("{}█", editing.text),
                Style::default().fg(Color::White),
            ),
        ]));
        if let Some(error) = &editing.error {
            footer_lines.push(Line::styled(
                format!(" ✗ {error}"),
                Style::default().fg(Color::Red),
            ));
        } else {
            footer_lines.push(Line::styled(
                format!(" {}", editing.hint),
                Style::default().fg(Color::DarkGray),
            ));
        }
    } else {
        match &app.point_page.message {
            Some(notice) => footer_lines.push(Line::styled(
                format!(" {}", notice.text),
                Style::default().fg(if notice.error {
                    Color::Red
                } else {
                    Color::Green
                }),
            )),
            None => footer_lines.push(Line::raw("")),
        }
        let editable = rows.iter().any(|row| row.field.is_some());
        let controls = if editable {
            " ↑↓/jk/PgUp/PgDn/Home/End 滚动 · Enter 编辑 * 字段 · Esc/i 关闭 · q 退出"
        } else {
            " ↑↓/jk/PgUp/PgDn/Home/End 滚动 · Esc/i 关闭 · q 退出（只读）"
        };
        footer_lines.push(Line::styled(controls, Style::default().fg(Color::DarkGray)));
    }
    frame.render_widget(Paragraph::new(footer_lines), footer_area);
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::handle_key;
    use crate::state::{Entry, LiveValue};
    use comm_core::PointQuality;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};
    use std::time::{SystemTime, UNIX_EPOCH};

    const BASE: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
description = "炉温"
point_kind = "telemetry"
engineering_unit = "°C"
engineering_unit_id = 4408652
data_type = "double"
initial_value = 25.0
access = "read_write"
read_roles = ["operator"]
write_roles = ["operator", "admin"]
history = true
sample_interval_ms = 500
deadband = 0.5
limits = { min = 0.0, max = 100.0 }

[points.simulation]
enabled = true
interval_ms = 1000
mode = "increment"
step = 1.0
min = 0.0
max = 100.0

[[points]]
id = "Tank"
parent = "Process"
browse_name = "Tank"
display_name = "Tank"
data_type = "struct"
access = "read_only"

[[points.struct.fields]]
id = "Level"
data_type = "double"
initial_value = 0.0
access = "read_only"

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_write"
"#;

    fn temp_path(name: &str) -> (PathBuf, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "opcua-point-page-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("points.toml");
        fs::write(&path, BASE).unwrap();
        (directory, path)
    }

    fn point_entry(name: &str) -> Entry {
        Entry {
            name: name.into(),
            depth: 1,
            node_id: NodeRef::string(1, name),
            data_type: "Double".into(),
            writable: true,
            metadata: comm_opcua::client::PointMetadata {
                description: Some("炉温".into()),
                engineering_unit: Some("°C".into()),
                engineering_unit_id: Some(4408652),
                point_kind: Some("Telemetry".into()),
                io_type: Some("AI".into()),
                ..Default::default()
            },
        }
    }

    fn app_with_config(name: &str) -> (PathBuf, PathBuf, App) {
        let (directory, path) = temp_path(name);
        let mut app = App::new();
        app.entries = vec![point_entry("Temperature")];
        app.browse_entries = app.entries.clone();
        app.refresh_visible();
        app.values.insert(
            "Temperature".into(),
            LiveValue::new(Some("25.5".into()), PointQuality::Good),
        );
        app.attach_points_config(path.clone());
        (directory, path, app)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn build_rows_show_runtime_and_editable_config_sections() {
        let (directory, _path, app) = app_with_config("rows");
        let entry = app.selected_entry().unwrap();
        let rows = build_rows(&app, entry, "Temperature", Instant::now());

        let section_of = |label: &str| {
            rows.iter()
                .find(|row| row.label == label)
                .unwrap_or_else(|| panic!("缺少行 {label}"))
                .section
        };
        assert_eq!(section_of("Value"), "Runtime");
        assert_eq!(section_of("Display name"), "Labels");
        let auth_access = rows
            .iter()
            .find(|row| row.section == "Authorization" && row.label == "Access")
            .unwrap();
        assert_eq!(auth_access.value, "read_write");
        assert_eq!(section_of("Step"), "Simulation");
        assert_eq!(section_of("Limits"), "Limits");
        assert_eq!(section_of("History"), "History");
        assert_eq!(section_of("Modbus"), "Modbus");

        let value = rows.iter().find(|row| row.label == "Value").unwrap();
        assert_eq!(value.value, "25.5");
        let display = rows.iter().find(|row| row.label == "Display name").unwrap();
        assert_eq!(display.field, Some(PointFieldKey::DisplayName));
        assert_eq!(display.value, "Temperature");
        let io_type = rows.iter().find(|row| row.label == "Io type").unwrap();
        assert_eq!(io_type.field, Some(PointFieldKey::IoType));
        assert_eq!(io_type.value, "-");
        let step = rows.iter().find(|row| row.label == "Step").unwrap();
        assert_eq!(step.field, Some(PointFieldKey::SimulationStep));
        let roles = rows.iter().find(|row| row.label == "Read roles").unwrap();
        assert_eq!(roles.value, "operator");
        let limits = rows.iter().find(|row| row.label == "Limits").unwrap();
        assert_eq!(limits.field, Some(PointFieldKey::Limits));
        assert_eq!(limits.value, "0 .. 100");

        // 旧 limits 兼容映射：同时展示为工程范围与写入限制。
        let range = rows
            .iter()
            .find(|row| row.label == "Engineering range")
            .unwrap();
        assert_eq!(range.section, "Ranges");
        assert_eq!(range.field, Some(PointFieldKey::EngineeringRange));
        assert_eq!(range.value, "0 .. 100");
        let write_limits = rows.iter().find(|row| row.label == "Write limits").unwrap();
        assert_eq!(write_limits.section, "Ranges");
        assert_eq!(write_limits.field, Some(PointFieldKey::WriteLimits));
        assert_eq!(write_limits.value, "0 .. 100");

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn struct_point_is_available_in_raw_config_and_limits_read_only() {
        let (directory, _path, mut app) = app_with_config("struct");
        app.entries = vec![Entry {
            name: "Tank".into(),
            depth: 1,
            node_id: NodeRef::string(1, "Tank"),
            data_type: "Object".into(),
            writable: false,
            metadata: Default::default(),
        }];
        app.refresh_visible();
        let entry = app.selected_entry().unwrap();
        let rows = build_rows(&app, entry, "Tank", Instant::now());
        let id_row = rows.iter().find(|row| row.label == "ID").unwrap();
        assert_eq!(id_row.value, "Tank");
        let display = rows.iter().find(|row| row.label == "Display name").unwrap();
        assert_eq!(display.field, Some(PointFieldKey::DisplayName));
        let range = rows
            .iter()
            .find(|row| row.label == "Engineering range")
            .unwrap();
        assert_eq!(range.field, None);
        assert_eq!(range.value, "(not applicable)");
        let write_limits = rows.iter().find(|row| row.label == "Write limits").unwrap();
        assert_eq!(write_limits.field, None);
        // 结构体点位没有 simulation，Modbus 明确显示未配置。
        let simulation = rows.iter().find(|row| row.label == "Simulation").unwrap();
        assert_eq!(simulation.value, "(not configured)");

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn client_without_config_is_read_only_and_shows_metadata() {
        let mut app = App::new();
        app.entries = vec![point_entry("Temperature")];
        app.browse_entries = app.entries.clone();
        app.refresh_visible();

        let rows = build_rows(
            &app,
            app.selected_entry().unwrap(),
            "Temperature",
            Instant::now(),
        );
        assert!(rows.iter().all(|row| row.field.is_none()));
        assert!(rows.iter().any(|row| row.section == "Metadata"));
        let io_type = rows
            .iter()
            .find(|row| row.section == "Metadata" && row.label == "Io type")
            .unwrap();
        assert_eq!(io_type.value, "AI");
        let config = rows.iter().find(|row| row.label == "Config").unwrap();
        assert!(config.value.contains("read-only"), "{}", config.value);
    }

    #[test]
    fn client_point_page_uses_server_stale_threshold() {
        let mut app = App::new();
        app.freshness = comm_core::FreshnessPolicy::from_millis(10_000).unwrap();
        let mut entry = point_entry("Temperature");
        entry.metadata.stale_after_ms = Some(200);
        app.entries = vec![entry];
        app.browse_entries = app.entries.clone();
        app.refresh_visible();

        let now = Instant::now();
        let mut live = LiveValue::new(Some("25.5".into()), PointQuality::Good);
        live.updated_at = now - std::time::Duration::from_millis(500);
        app.values.insert("Temperature".into(), live);

        let rows = build_rows(&app, app.selected_entry().unwrap(), "Temperature", now);
        let quality = rows.iter().find(|row| row.label == "Quality").unwrap();
        assert_eq!(
            quality.value, "Uncertain",
            "应按服务端 200ms 逐点阈值把 500ms 前的 Good 值降级"
        );
        let stale_after = rows.iter().find(|row| row.label == "Stale after").unwrap();
        assert_eq!(stale_after.value, "200 ms");
    }

    #[test]
    fn parse_field_input_validates_values() {
        let config: PointsConfig = toml::from_str(BASE).unwrap();
        let point = &config.points[0];

        assert!(parse_field_input(point, PointFieldKey::DisplayName, "  ").is_err());
        assert_eq!(
            parse_field_input(point, PointFieldKey::DisplayName, " 温度 ").unwrap(),
            PointField::DisplayName("温度".into())
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::Description, "").unwrap(),
            PointField::Description(None)
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::PointKind, "Setpoint").unwrap(),
            PointField::PointKind(PointKind::Setpoint)
        );
        assert!(parse_field_input(point, PointFieldKey::PointKind, "other").is_err());
        assert_eq!(
            parse_field_input(point, PointFieldKey::IoType, "AI").unwrap(),
            PointField::IoType(Some(PointIoType::Ai))
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::IoType, "").unwrap(),
            PointField::IoType(None)
        );
        assert!(parse_field_input(point, PointFieldKey::IoType, "analog").is_err());
        assert_eq!(
            parse_field_input(point, PointFieldKey::Access, "RO").unwrap(),
            PointField::Access(PointAccess::ReadOnly)
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::ReadRoles, "operator, admin").unwrap(),
            PointField::ReadRoles(Some(vec!["operator".into(), "admin".into()]))
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::ReadRoles, " operator , ").unwrap(),
            PointField::ReadRoles(Some(vec!["operator".into()]))
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::ReadRoles, "").unwrap(),
            PointField::ReadRoles(None)
        );
        assert!(parse_field_input(point, PointFieldKey::ReadRoles, "a, a").is_err());
        assert_eq!(
            parse_field_input(point, PointFieldKey::History, "false").unwrap(),
            PointField::History(false)
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::SampleIntervalMs, "inherit").unwrap(),
            PointField::SampleIntervalMs(None)
        );
        assert!(parse_field_input(point, PointFieldKey::SampleIntervalMs, "0").is_err());
        assert_eq!(
            parse_field_input(point, PointFieldKey::SampleIntervalMs, "250").unwrap(),
            PointField::SampleIntervalMs(Some(250))
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::Deadband, "").unwrap(),
            PointField::Deadband(None)
        );
        assert!(parse_field_input(point, PointFieldKey::Deadband, "-1").is_err());
        assert_eq!(
            parse_field_input(point, PointFieldKey::Deadband, "0.25").unwrap(),
            PointField::Deadband(Some(0.25))
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::EngineeringUnitId, "").unwrap(),
            PointField::EngineeringUnitId(None)
        );
        assert!(parse_field_input(point, PointFieldKey::EngineeringUnitId, "-1").is_err());
        assert_eq!(
            parse_field_input(point, PointFieldKey::EngineeringUnitId, "4408652").unwrap(),
            PointField::EngineeringUnitId(Some(4408652))
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::Limits, "0..100").unwrap(),
            PointField::Limits(Some(LimitsConfig {
                min: 0.0,
                max: 100.0
            }))
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::Limits, "-").unwrap(),
            PointField::Limits(None)
        );
        assert!(parse_field_input(point, PointFieldKey::Limits, "5, 1").is_err());
        assert_eq!(
            parse_field_input(point, PointFieldKey::EngineeringRange, "0, 200").unwrap(),
            PointField::EngineeringRange(Some(EngineeringRange::new(0.0, 200.0)))
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::EngineeringRange, "-").unwrap(),
            PointField::EngineeringRange(None)
        );
        assert!(parse_field_input(point, PointFieldKey::EngineeringRange, "200, 0").is_err());
        assert_eq!(
            parse_field_input(point, PointFieldKey::WriteLimits, "0, 150").unwrap(),
            PointField::WriteLimits(Some(WriteLimits::new(0.0, 150.0)))
        );
        assert_eq!(
            parse_field_input(point, PointFieldKey::WriteLimits, "-").unwrap(),
            PointField::WriteLimits(None)
        );
        assert!(parse_field_input(point, PointFieldKey::WriteLimits, "150, 0").is_err());
        assert_eq!(
            parse_field_input(point, PointFieldKey::SimulationStep, "2.5").unwrap(),
            PointField::SimulationStep(2.5)
        );
        assert!(parse_field_input(point, PointFieldKey::SimulationStep, "0").is_err());
        assert!(parse_field_input(point, PointFieldKey::SimulationMin, "100").is_err());
        assert!(parse_field_input(point, PointFieldKey::SimulationMax, "0").is_err());
    }

    #[test]
    fn edit_flow_writes_file_and_updates_snapshot() {
        let (directory, path, mut app) = app_with_config("edit");
        handle_key(&mut app, key(KeyCode::Char('i')));
        assert!(app.point_page.open);
        let entry = app.point_page.entry.clone().unwrap();
        let rows = build_rows(&app, &entry, "Temperature", Instant::now());
        app.point_page.selected = rows
            .iter()
            .position(|row| row.field == Some(PointFieldKey::DisplayName))
            .unwrap();
        handle_key(&mut app, key(KeyCode::Enter));
        let editing = app.point_page.editing.as_ref().unwrap();
        assert_eq!(editing.field, PointFieldKey::DisplayName);
        assert_eq!(editing.text, "Temperature");

        app.point_page.editing.as_mut().unwrap().text = "炉温".into();
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(app.point_page.editing.is_none());
        let notice = app.point_page.message.as_ref().expect("保存提示");
        assert!(notice.text.contains("已写回"));
        assert!(
            notice.text.contains("请重启服务端"),
            "非历史字段写回应提示需重启服务端: {}",
            notice.text
        );
        assert!(app.logs.iter().any(|line| line.contains("[PointEdit]")));
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("display_name = \"炉温\""), "{on_disk}");
        assert!(on_disk.contains("id = \"Tank\""), "其他点位与注释必须保留");
        let snapshot = app.points_config.as_ref().unwrap();
        assert_eq!(snapshot.config.points[0].display_name, "炉温");
        assert!(directory.join("points.toml.bak").exists());

        // 只读行回车不会进入编辑态。
        app.point_page.selected = rows.iter().position(|row| row.label == "ID").unwrap();
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(app.point_page.editing.is_none());
        assert!(
            app.point_page
                .message
                .as_ref()
                .is_some_and(|notice| notice.text.contains("只读"))
        );

        // 非法输入：显示错误并保留输入态，磁盘文件不变。
        app.point_page.selected = rows
            .iter()
            .position(|row| row.field == Some(PointFieldKey::EngineeringUnitId))
            .unwrap();
        handle_key(&mut app, key(KeyCode::Enter));
        app.point_page.editing.as_mut().unwrap().text = "-5".into();
        handle_key(&mut app, key(KeyCode::Enter));
        let editing = app
            .point_page
            .editing
            .as_ref()
            .expect("校验失败应保留输入态");
        assert!(
            editing
                .error
                .as_deref()
                .is_some_and(|error| error.contains("不能为负数")),
            "{:?}",
            editing.error
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), on_disk);

        // Esc 先取消编辑，再关闭页面。
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.point_page.editing.is_none());
        assert!(app.point_page.open);
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(!app.point_page.open);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn page_navigation_and_draw_smoke() {
        let (directory, _path, mut app) = app_with_config("draw");
        handle_key(&mut app, key(KeyCode::Char('i')));
        assert!(app.point_page.open);
        handle_key(&mut app, key(KeyCode::End));
        let entry = app.point_page.entry.clone().unwrap();
        let rows = build_rows(&app, &entry, "Temperature", Instant::now());
        assert_eq!(app.point_page.selected, rows.len() - 1);
        handle_key(&mut app, key(KeyCode::Home));
        assert_eq!(app.point_page.selected, 0);

        let mut terminal = Terminal::new(TestBackend::new(100, 34)).unwrap();
        terminal
            .draw(|frame| crate::view::draw(frame, &app, "opc.tcp://127.0.0.1:0", "SERVER"))
            .unwrap();
        let text = buffer_text(&terminal);
        assert!(text.contains("Point · Temperature"), "{text}");
        assert!(text.contains("Runtime"));
        assert!(text.contains("Display name"));
        let compact: String = text.split_whitespace().collect();
        assert!(compact.contains("Enter编辑"), "{text}");

        // 编辑态渲染不应 panic，并显示输入框提示。
        app.point_page.selected = rows
            .iter()
            .position(|row| row.field == Some(PointFieldKey::DisplayName))
            .unwrap();
        start_edit(&mut app);
        terminal
            .draw(|frame| crate::view::draw(frame, &app, "opc.tcp://127.0.0.1:0", "SERVER"))
            .unwrap();
        let text = buffer_text(&terminal);
        assert!(text.contains("Edit Display name:"), "{text}");

        // 小窗口也不应 panic。
        let mut small = Terminal::new(TestBackend::new(40, 8)).unwrap();
        small
            .draw(|frame| crate::view::draw(frame, &app, "opc.tcp://127.0.0.1:0", "SERVER"))
            .unwrap();

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn external_file_change_refreshes_snapshot() {
        let (directory, path, mut app) = app_with_config("refresh");
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(
            &path,
            BASE.replace("display_name = \"Temperature\"", "display_name = \"炉温\""),
        )
        .unwrap();
        app.refresh_points_config_if_changed();
        let snapshot = app.points_config.as_ref().unwrap();
        assert_eq!(snapshot.config.points[0].display_name, "炉温");
        assert!(app.logs.iter().any(|line| line.contains("重新加载")));
        let logs_before = app.logs.len();
        app.refresh_points_config_if_changed();
        assert_eq!(app.logs.len(), logs_before, "未变化时不应重复读盘/记日志");

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn editing_simulation_on_double_point_without_table_creates_it() {
        let (directory, path, mut app) = app_with_config("auto-sim");
        app.entries = vec![point_entry("Pressure")];
        app.browse_entries = app.entries.clone();
        app.refresh_visible();
        handle_key(&mut app, key(KeyCode::Char('i')));
        let entry = app.point_page.entry.clone().unwrap();
        let rows = build_rows(&app, &entry, "Pressure", Instant::now());
        let step_index = rows
            .iter()
            .position(|row| row.field == Some(PointFieldKey::SimulationStep))
            .expect("无模拟段的 double 点位应可编辑 Step");
        app.point_page.selected = step_index;
        handle_key(&mut app, key(KeyCode::Enter));
        assert_eq!(
            app.point_page.editing.as_ref().unwrap().text,
            DEFAULT_SIMULATION_STEP.to_string()
        );

        app.point_page.editing.as_mut().unwrap().text = "2.5".into();
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(app.point_page.editing.is_none());
        let snapshot = app.points_config.as_ref().unwrap();
        let pressure = snapshot
            .config
            .points
            .iter()
            .find(|point| point.id == "Pressure")
            .unwrap();
        let simulation = pressure.simulation.as_ref().expect("应已创建模拟段");
        assert_eq!(simulation.step, 2.5);
        assert_eq!(simulation.interval_ms, DEFAULT_SIMULATION_INTERVAL_MS);
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("step = 2.5"), "{on_disk}");

        let _ = fs::remove_dir_all(directory);
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                if let Some(cell) = buffer.cell((x, y)) {
                    text.push_str(cell.symbol());
                }
            }
            text.push('\n');
        }
        text
    }
}
