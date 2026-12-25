//! 点位字段写回：只修改 `[[points]]` 里 `id` 匹配的那一项。
//!
//! 与 `comm-config` 的安全页写回同一套做法：用 `toml_edit` 就地改表，保留注释与
//! 其他字段；写前校验、备份 `.bak`、原子替换，写后重新加载校验，失败回滚原文件。
//! 服务端监听 `points.toml` 时仅自动热更新 `[history]` 与点位历史字段、点位/数据源陈旧阈值（以及纯 DTSP 映射变更，可组合）；
//! 其余字段写回后需重启服务端生效。

use crate::{
    domain::{EngineeringRange, WriteLimits},
    loader::load_points_raw,
    points::{LimitsConfig, PointAccess, PointIoType, PointKind, PointsConfig, ViewConfig},
    validator::validate_points,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process,
};

/// 一个可写回的点位字段及其新值。
#[derive(Clone, Debug, PartialEq)]
pub enum PointField {
    DisplayName(String),
    /// `None` 表示删除该字段。
    Description(Option<String>),
    EngineeringUnit(Option<String>),
    EngineeringUnitId(Option<i32>),
    PointKind(PointKind),
    IoType(Option<PointIoType>),
    Access(PointAccess),
    ReadRoles(Option<Vec<String>>),
    WriteRoles(Option<Vec<String>>),
    History(bool),
    SampleIntervalMs(Option<u64>),
    Deadband(Option<f64>),
    /// 工程量程（映射为 OPC UA EURange）；`None` 表示删除该字段。
    EngineeringRange(Option<EngineeringRange>),
    /// 外部写入限制；`None` 表示删除该字段。
    WriteLimits(Option<WriteLimits>),
    /// 旧版 limits（已弃用）；保留编辑能力以兼容旧配置文件。
    Limits(Option<LimitsConfig>),
    /// 以下字段要求点位已配置 `[points.simulation]`。
    SimulationEnabled(bool),
    SimulationIntervalMs(u64),
    SimulationStep(f64),
    SimulationMin(f64),
    SimulationMax(f64),
}

impl PointField {
    /// 配置里的字段名（用于日志与提示）。
    pub const fn key(&self) -> &'static str {
        match self {
            Self::DisplayName(_) => "display_name",
            Self::Description(_) => "description",
            Self::EngineeringUnit(_) => "engineering_unit",
            Self::EngineeringUnitId(_) => "engineering_unit_id",
            Self::PointKind(_) => "point_kind",
            Self::IoType(_) => "io_type",
            Self::Access(_) => "access",
            Self::ReadRoles(_) => "read_roles",
            Self::WriteRoles(_) => "write_roles",
            Self::History(_) => "history",
            Self::SampleIntervalMs(_) => "sample_interval_ms",
            Self::Deadband(_) => "deadband",
            Self::EngineeringRange(_) => "engineering_range",
            Self::WriteLimits(_) => "write_limits",
            Self::Limits(_) => "limits",
            Self::SimulationEnabled(_) => "simulation.enabled",
            Self::SimulationIntervalMs(_) => "simulation.interval_ms",
            Self::SimulationStep(_) => "simulation.step",
            Self::SimulationMin(_) => "simulation.min",
            Self::SimulationMax(_) => "simulation.max",
        }
    }
}

/// 一次点位字段写回的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct PointEditResult {
    /// 值本来就一致时为 `false`，此时不写盘也不产生备份。
    pub changed: bool,
    /// 写盘前的 `.bak` 备份路径。
    pub backup: Option<PathBuf>,
    /// 写回后从磁盘重新加载的原始点位配置（不展开结构体）。
    pub config: PointsConfig,
}

/// 更新指定点位的一个字段，返回写回后的原始点位配置。
pub fn update_point_field(
    path: &Path,
    point_id: &str,
    field: &PointField,
) -> Result<PointEditResult> {
    ensure!(!point_id.trim().is_empty(), "点位 ID 不能为空");

    let original = fs::read_to_string(path)
        .with_context(|| format!("读取点位配置失败: {}", path.display()))?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .with_context(|| format!("TOML 解析失败: {}", path.display()))?;
    let before = document.to_string();

    let points = document
        .get_mut("points")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .with_context(|| format!("点位配置缺少 points 数组: {}", path.display()))?;
    let table = points
        .iter_mut()
        .find(|table| table.get("id").and_then(toml_edit::Item::as_str) == Some(point_id))
        .with_context(|| format!("找不到点位: {point_id}"))?;

    apply_field(table, point_id, field)?;

    commit_document(path, original, before, document.to_string())
}

/// 在 `points.toml` 末尾追加一个 double 遥测点位（带默认模拟段）。
///
/// 库函数，供测试/工程脚本使用：新点位挂在 `parent` 下，
/// `browse_name` / `display_name` 取 `id`，初值 0.0，可读写。
/// 点位增删属于工程操作，TUI 监控界面不提供入口（走编辑文件 + 重启服务端）。
pub fn add_double_point(
    path: &Path,
    id: &str,
    parent: &str,
    namespace: Option<&str>,
) -> Result<PointEditResult> {
    let id = id.trim();
    ensure!(!id.is_empty(), "新点位 ID 不能为空");
    ensure!(!parent.trim().is_empty(), "新点位 parent 不能为空");

    let original = fs::read_to_string(path)
        .with_context(|| format!("读取点位配置失败: {}", path.display()))?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .with_context(|| format!("TOML 解析失败: {}", path.display()))?;
    let before = document.to_string();

    let points = document
        .get_mut("points")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .with_context(|| format!("点位配置缺少 points 数组: {}", path.display()))?;
    ensure!(
        !points
            .iter()
            .any(|table| table.get("id").and_then(toml_edit::Item::as_str) == Some(id)),
        "点位 ID 已存在: {id}"
    );

    let mut table = toml_edit::Table::new();
    table.insert("id", toml_edit::value(id));
    if let Some(namespace) = namespace.map(str::trim).filter(|ns| !ns.is_empty()) {
        table.insert("namespace", toml_edit::value(namespace));
    }
    table.insert("parent", toml_edit::value(parent));
    table.insert("browse_name", toml_edit::value(id));
    table.insert("display_name", toml_edit::value(id));
    table.insert("point_kind", toml_edit::value("telemetry"));
    table.insert("data_type", toml_edit::value("double"));
    table.insert("initial_value", toml_edit::value(0.0));
    table.insert("access", toml_edit::value("read_write"));
    table.insert(
        "simulation",
        toml_edit::Item::Table(default_simulation_table()),
    );
    points.push(table);

    commit_document(path, original, before, document.to_string())
}

/// 整体写回 `[[views]]`：按 View ID 原位更新已有条目、追加新条目、删除被移除的条目。
///
/// 与点位字段写回相同：保留其他配置与注释，写前校验、备份 `.bak`、原子替换，
/// 写后重新加载校验，失败恢复原文件。
pub fn replace_views(path: &Path, views: &[ViewConfig]) -> Result<PointEditResult> {
    let original = fs::read_to_string(path)
        .with_context(|| format!("读取点位配置失败: {}", path.display()))?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .with_context(|| format!("TOML 解析失败: {}", path.display()))?;
    let before = document.to_string();

    apply_views(&mut document, views)?;

    commit_document(path, original, before, document.to_string())
}

fn apply_views(document: &mut toml_edit::DocumentMut, views: &[ViewConfig]) -> Result<()> {
    if views.is_empty() {
        document.remove("views");
        return Ok(());
    }
    if document.get("views").is_none() {
        document["views"] = toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    }
    let tables = document
        .get_mut("views")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .context("点位配置里的 views 不是 [[views]] 数组表")?;
    let desired_ids: HashSet<&str> = views.iter().map(|view| view.id.as_str()).collect();
    for index in (0..tables.len()).rev() {
        let keep = tables
            .get(index)
            .and_then(|table| table.get("id"))
            .and_then(toml_edit::Item::as_str)
            .is_some_and(|id| desired_ids.contains(id));
        if !keep {
            tables.remove(index);
        }
    }
    for view in views {
        let existing = tables.iter_mut().find(|table| {
            table.get("id").and_then(toml_edit::Item::as_str) == Some(view.id.as_str())
        });
        match existing {
            Some(table) => update_view_table(table, view),
            None => tables.push(view_table(view)),
        }
    }
    Ok(())
}

fn view_table(view: &ViewConfig) -> toml_edit::Table {
    let mut table = toml_edit::Table::new();
    update_view_table(&mut table, view);
    table
}

fn update_view_table(table: &mut toml_edit::Table, view: &ViewConfig) {
    table.insert("id", toml_edit::value(view.id.as_str()));
    set_optional_string(table, "namespace", view.namespace.as_deref());
    set_optional_string(table, "browse_name", view.browse_name.as_deref());
    table.insert("display_name", toml_edit::value(view.display_name.as_str()));
    set_optional_string(table, "description", view.description.as_deref());
    let mut nodes = toml_edit::Array::new();
    for node in &view.nodes {
        nodes.push(node.as_str());
    }
    table.insert(
        "nodes",
        toml_edit::Item::Value(toml_edit::Value::Array(nodes)),
    );
}

/// 从 `points.toml` 删除 `id` 匹配的点位条目。
///
/// 库函数，供测试/工程脚本使用；TUI 监控界面不提供删除入口。
/// 结构体父条目删除即整体删除（字段在加载时展开，不在文件里单列）；
/// 若其他点位仍以被删 ID 为 parent，校验会拒绝并保持原文件。
pub fn delete_point(path: &Path, point_id: &str) -> Result<PointEditResult> {
    ensure!(!point_id.trim().is_empty(), "点位 ID 不能为空");

    let original = fs::read_to_string(path)
        .with_context(|| format!("读取点位配置失败: {}", path.display()))?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .with_context(|| format!("TOML 解析失败: {}", path.display()))?;
    let before = document.to_string();

    let points = document
        .get_mut("points")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .with_context(|| format!("点位配置缺少 points 数组: {}", path.display()))?;
    let index = points
        .iter()
        .position(|table| table.get("id").and_then(toml_edit::Item::as_str) == Some(point_id))
        .with_context(|| format!("找不到点位: {point_id}"))?;
    points.remove(index);

    commit_document(path, original, before, document.to_string())
}

/// 校验 → 备份 `.bak` → 原子替换 → 写后重新加载校验，失败回滚原文件。
fn commit_document(
    path: &Path,
    original: String,
    before: String,
    edited: String,
) -> Result<PointEditResult> {
    if edited == before {
        return Ok(PointEditResult {
            changed: false,
            backup: None,
            config: load_points_raw(path)?,
        });
    }
    validate_edited(&edited, path)?;

    let backup = backup_path(path);
    fs::write(&backup, original.as_bytes())
        .with_context(|| format!("备份点位配置失败: {}", backup.display()))?;
    if let Err(error) = write_atomic(path, edited.as_bytes()) {
        let _ = fs::write(path, original.as_bytes());
        return Err(error).with_context(|| format!("写回点位配置失败: {}", path.display()));
    }

    // 写后重新加载并校验：磁盘上的文件必须仍然是合法点位配置。
    match load_and_validate(path) {
        Ok(config) => Ok(PointEditResult {
            changed: true,
            backup: Some(backup),
            config,
        }),
        Err(error) => {
            let _ = fs::write(path, original.as_bytes());
            Err(error).context("写回后点位配置校验失败，已恢复原文件")
        }
    }
}

fn apply_field(table: &mut toml_edit::Table, point_id: &str, field: &PointField) -> Result<()> {
    match field {
        PointField::DisplayName(value) => {
            ensure!(!value.trim().is_empty(), "display_name 不能为空");
            table.insert("display_name", toml_edit::value(value.as_str()));
        }
        PointField::Description(value) => {
            set_optional_string(table, "description", value.as_deref())
        }
        PointField::EngineeringUnit(value) => {
            set_optional_string(table, "engineering_unit", value.as_deref())
        }
        PointField::EngineeringUnitId(value) => match value {
            Some(value) => {
                let value = i64::from(*value);
                table.insert("engineering_unit_id", toml_edit::value(value));
            }
            None => {
                table.remove("engineering_unit_id");
            }
        },
        PointField::PointKind(kind) => {
            table.insert("point_kind", toml_edit::value(kind_value(*kind)));
        }
        PointField::IoType(io_type) => match io_type {
            Some(io_type) => {
                table.insert("io_type", toml_edit::value(io_type_value(*io_type)));
            }
            None => {
                table.remove("io_type");
            }
        },
        PointField::Access(access) => {
            table.insert("access", toml_edit::value(access_value(access)));
        }
        PointField::ReadRoles(roles) => set_roles(table, "read_roles", roles.as_deref()),
        PointField::WriteRoles(roles) => set_roles(table, "write_roles", roles.as_deref()),
        PointField::History(enabled) => {
            table.insert("history", toml_edit::value(*enabled));
        }
        PointField::SampleIntervalMs(value) => match value {
            Some(value) => {
                let value = i64::try_from(*value).context("sample_interval_ms 超出范围")?;
                table.insert("sample_interval_ms", toml_edit::value(value));
            }
            None => {
                table.remove("sample_interval_ms");
            }
        },
        PointField::Deadband(value) => match value {
            Some(value) => {
                table.insert("deadband", toml_edit::value(*value));
            }
            None => {
                table.remove("deadband");
            }
        },
        PointField::EngineeringRange(range) => {
            migrate_legacy_limits(table);
            match range {
                Some(range) => {
                    set_inline_numbers(
                        table,
                        "engineering_range",
                        "low",
                        range.low,
                        "high",
                        range.high,
                    );
                }
                None => {
                    table.remove("engineering_range");
                }
            }
        }
        PointField::WriteLimits(limits) => {
            migrate_legacy_limits(table);
            match limits {
                Some(limits) => {
                    set_inline_numbers(table, "write_limits", "min", limits.min, "max", limits.max);
                }
                None => {
                    table.remove("write_limits");
                }
            }
        }
        PointField::Limits(limits) => match limits {
            Some(limits) => {
                let mut inline = toml_edit::InlineTable::new();
                inline.insert("min", limits.min.into());
                inline.insert("max", limits.max.into());
                table.insert(
                    "limits",
                    toml_edit::Item::Value(toml_edit::Value::InlineTable(inline)),
                );
            }
            None => {
                table.remove("limits");
            }
        },
        PointField::SimulationEnabled(value) => {
            simulation_table(table, point_id)?.insert("enabled", toml_edit::value(*value));
        }
        PointField::SimulationIntervalMs(value) => {
            let value = i64::try_from(*value).context("simulation.interval_ms 超出范围")?;
            simulation_table(table, point_id)?.insert("interval_ms", toml_edit::value(value));
        }
        PointField::SimulationStep(value) => {
            simulation_table(table, point_id)?.insert("step", toml_edit::value(*value));
        }
        PointField::SimulationMin(value) => {
            simulation_table(table, point_id)?.insert("min", toml_edit::value(*value));
        }
        PointField::SimulationMax(value) => {
            simulation_table(table, point_id)?.insert("max", toml_edit::value(*value));
        }
    }
    Ok(())
}

/// 新建模拟段的默认值；TUI 预填与自动创建共用。
pub const DEFAULT_SIMULATION_INTERVAL_MS: u64 = 1000;
pub const DEFAULT_SIMULATION_STEP: f64 = 1.0;
pub const DEFAULT_SIMULATION_MIN: f64 = 0.0;
pub const DEFAULT_SIMULATION_MAX: f64 = 100.0;

fn default_simulation_table() -> toml_edit::Table {
    let mut simulation = toml_edit::Table::new();
    simulation.insert("enabled", toml_edit::value(true));
    simulation.insert(
        "interval_ms",
        toml_edit::value(
            i64::try_from(DEFAULT_SIMULATION_INTERVAL_MS).expect("默认间隔在 i64 范围内"),
        ),
    );
    simulation.insert("mode", toml_edit::value("increment"));
    simulation.insert("step", toml_edit::value(DEFAULT_SIMULATION_STEP));
    simulation.insert("min", toml_edit::value(DEFAULT_SIMULATION_MIN));
    simulation.insert("max", toml_edit::value(DEFAULT_SIMULATION_MAX));
    simulation
}

fn simulation_table<'a>(
    table: &'a mut toml_edit::Table,
    point_id: &str,
) -> Result<&'a mut toml_edit::Table> {
    if table.get("simulation").is_none() {
        let data_type = table
            .get("data_type")
            .and_then(toml_edit::Item::as_str)
            .unwrap_or_default();
        ensure!(
            data_type == "double",
            "点位 {point_id} 未配置 [points.simulation]（仅 double 点位可创建）"
        );
        table.insert(
            "simulation",
            toml_edit::Item::Table(default_simulation_table()),
        );
    }
    table
        .get_mut("simulation")
        .and_then(toml_edit::Item::as_table_mut)
        .with_context(|| format!("点位 {point_id} 的 simulation 不是 TOML 表"))
}

/// 写入 `{ key = { k1 = v1, k2 = v2 } }` 形式的数值范围表。
fn set_inline_numbers(
    table: &mut toml_edit::Table,
    key: &str,
    k1: &str,
    v1: f64,
    k2: &str,
    v2: f64,
) {
    let mut inline = toml_edit::InlineTable::new();
    inline.insert(k1, v1.into());
    inline.insert(k2, v2.into());
    table.insert(
        key,
        toml_edit::Item::Value(toml_edit::Value::InlineTable(inline)),
    );
}

/// 编辑新范围字段前把旧 `limits` 就地迁移为 `engineering_range` + `write_limits`。
///
/// 旧 `limits` 同时具备量程与写入限制语义；直接删除会静默改变行为，因此先按等值迁移
/// 两个新字段，再移除旧键，保证编辑后的配置通过“不得混用”校验且语义不变。
fn migrate_legacy_limits(table: &mut toml_edit::Table) {
    let numbers = table.get("limits").and_then(|item| {
        if let Some(limits) = item.as_table() {
            limits
                .get("min")
                .and_then(toml_edit::Item::as_value)
                .and_then(toml_number)
                .zip(
                    limits
                        .get("max")
                        .and_then(toml_edit::Item::as_value)
                        .and_then(toml_number),
                )
        } else if let Some(toml_edit::Value::InlineTable(inline)) = item.as_value() {
            inline
                .get("min")
                .and_then(toml_number)
                .zip(inline.get("max").and_then(toml_number))
        } else {
            None
        }
    });
    let Some((min, max)) = numbers else {
        return;
    };
    table.remove("limits");
    if table.get("engineering_range").is_none() {
        set_inline_numbers(table, "engineering_range", "low", min, "high", max);
    }
    if table.get("write_limits").is_none() {
        set_inline_numbers(table, "write_limits", "min", min, "max", max);
    }
}

fn toml_number(value: &toml_edit::Value) -> Option<f64> {
    value
        .as_float()
        .or_else(|| value.as_integer().map(|number| number as f64))
}

fn set_optional_string(table: &mut toml_edit::Table, key: &str, value: Option<&str>) {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => {
            table.insert(key, toml_edit::value(value));
        }
        None => {
            table.remove(key);
        }
    }
}

fn set_roles(table: &mut toml_edit::Table, key: &str, roles: Option<&[String]>) {
    match roles.filter(|roles| !roles.is_empty()) {
        Some(roles) => {
            let mut array = toml_edit::Array::new();
            for role in roles {
                array.push(role.as_str());
            }
            table.insert(key, toml_edit::Item::Value(toml_edit::Value::Array(array)));
        }
        None => {
            table.remove(key);
        }
    }
}

const fn kind_value(kind: PointKind) -> &'static str {
    match kind {
        PointKind::Telemetry => "telemetry",
        PointKind::Setpoint => "setpoint",
        PointKind::Status => "status",
        PointKind::Command => "command",
    }
}

const fn io_type_value(io_type: PointIoType) -> &'static str {
    match io_type {
        PointIoType::Ai => "ai",
        PointIoType::Ao => "ao",
        PointIoType::Di => "di",
        PointIoType::Do => "do",
    }
}

fn access_value(access: &PointAccess) -> &'static str {
    match access {
        PointAccess::ReadOnly => "read_only",
        PointAccess::ReadWrite => "read_write",
    }
}

fn validate_edited(contents: &str, path: &Path) -> Result<()> {
    let raw: PointsConfig = toml::from_str(contents)
        .with_context(|| format!("写回后的点位配置解析失败: {}", path.display()))?;
    let expanded = raw
        .expand_structs()
        .map_err(|message| anyhow::anyhow!("{}: {message}", path.display()))?;
    validate_points(&expanded)
}

fn load_and_validate(path: &Path) -> Result<PointsConfig> {
    let raw = load_points_raw(path)?;
    let expanded = raw
        .clone()
        .expand_structs()
        .map_err(|message| anyhow::anyhow!("{}: {message}", path.display()))?;
    validate_points(&expanded)?;
    Ok(raw)
}

fn backup_path(config_path: &Path) -> PathBuf {
    let file_name = config_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("points.toml");
    config_path.with_file_name(format!("{file_name}.bak"))
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建点位配置目录失败: {}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("points.toml");
    let temporary = path.with_file_name(format!(".{file_name}.tmp.{}", process::id()));
    fs::write(&temporary, contents)
        .with_context(|| format!("写入临时点位配置失败: {}", temporary.display()))?;
    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path).with_context(|| format!("移除旧点位配置失败: {}", path.display()))?;
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("替换点位配置失败: {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    const BASE: &str = r#"# 顶部注释必须保留
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

# 点位注释必须保留
[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
description = "旧描述"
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
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_only"

[[points]]
id = "PumpRunning"
parent = "Process"
browse_name = "PumpRunning"
display_name = "PumpRunning"
data_type = "boolean"
initial_value = false
access = "read_only"
"#;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("opcua-points-{name}-{}-{nanos}", process::id()));
        fs::create_dir_all(&path).expect("创建临时目录失败");
        path
    }

    fn write_base(name: &str) -> (PathBuf, PathBuf) {
        let directory = temp_dir(name);
        let path = directory.join("points.toml");
        fs::write(&path, BASE).unwrap();
        (directory, path)
    }

    #[test]
    fn writes_display_name_and_preserves_comments_and_other_points() {
        let (directory, path) = write_base("display");
        let result = update_point_field(
            &path,
            "Temperature",
            &PointField::DisplayName("温度".into()),
        )
        .unwrap();

        assert!(result.changed);
        assert_eq!(result.backup, Some(directory.join("points.toml.bak")));
        assert_eq!(
            fs::read_to_string(result.backup.as_ref().unwrap()).unwrap(),
            BASE
        );
        let edited = fs::read_to_string(&path).unwrap();
        assert!(edited.contains("# 顶部注释必须保留"));
        assert!(edited.contains("# 点位注释必须保留"));
        assert!(edited.contains("display_name = \"温度\""));
        assert!(edited.contains("id = \"Pressure\""));
        assert!(!edited.contains("display_name = \"Temperature\""));
        let config = result.config;
        assert_eq!(config.points.len(), 3);
        assert_eq!(config.points[0].display_name, "温度");
        assert_eq!(config.points[1].display_name, "Pressure");

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn unchanged_value_does_not_write_or_backup() {
        let (directory, path) = write_base("unchanged");
        let result = update_point_field(
            &path,
            "Temperature",
            &PointField::DisplayName("Temperature".into()),
        )
        .unwrap();

        assert!(!result.changed);
        assert_eq!(result.backup, None);
        assert_eq!(fs::read_to_string(&path).unwrap(), BASE);
        assert!(!directory.join("points.toml.bak").exists());

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn updates_authorization_and_optional_fields() {
        let (directory, path) = write_base("auth");

        update_point_field(
            &path,
            "Temperature",
            &PointField::Access(PointAccess::ReadOnly),
        )
        .unwrap();
        update_point_field(
            &path,
            "Temperature",
            &PointField::ReadRoles(Some(vec!["operator".into(), "viewer".into()])),
        )
        .unwrap();
        update_point_field(&path, "Temperature", &PointField::WriteRoles(None)).unwrap();
        update_point_field(
            &path,
            "Temperature",
            &PointField::PointKind(PointKind::Setpoint),
        )
        .unwrap();
        update_point_field(&path, "Temperature", &PointField::Description(None)).unwrap();
        update_point_field(&path, "Temperature", &PointField::EngineeringUnitId(None)).unwrap();
        let result = update_point_field(&path, "Temperature", &PointField::History(false)).unwrap();

        let point = &result.config.points[0];
        assert_eq!(point.access, PointAccess::ReadOnly);
        assert_eq!(
            point.read_roles,
            Some(vec!["operator".to_owned(), "viewer".to_owned()])
        );
        assert_eq!(point.write_roles, None);
        assert_eq!(point.point_kind, PointKind::Setpoint);
        assert_eq!(point.description, None);
        assert_eq!(point.engineering_unit_id, None);
        assert!(!point.history);
        let edited = fs::read_to_string(&path).unwrap();
        assert!(edited.contains("point_kind = \"setpoint\""));
        assert!(edited.contains("access = \"read_only\""));
        assert!(!edited.contains("write_roles"));
        assert!(!edited.contains("engineering_unit_id"));

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn updates_and_clears_io_type() {
        let (directory, path) = write_base("io-type");

        let result = update_point_field(
            &path,
            "Temperature",
            &PointField::IoType(Some(PointIoType::Ai)),
        )
        .unwrap();
        assert!(result.changed);
        assert_eq!(result.config.points[0].io_type, Some(PointIoType::Ai));
        let edited = fs::read_to_string(&path).unwrap();
        assert!(edited.contains("io_type = \"ai\""));
        assert!(edited.contains("# 点位注释必须保留"));

        let result = update_point_field(&path, "Temperature", &PointField::IoType(None)).unwrap();
        assert!(result.changed);
        assert_eq!(result.config.points[0].io_type, None);
        let edited = fs::read_to_string(&path).unwrap();
        assert!(!edited.contains("io_type"));
        assert!(edited.contains("# 点位注释必须保留"));

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn updates_history_limits_and_simulation_fields() {
        let (directory, path) = write_base("simulation");

        update_point_field(
            &path,
            "Temperature",
            &PointField::SampleIntervalMs(Some(250)),
        )
        .unwrap();
        update_point_field(&path, "Temperature", &PointField::Deadband(Some(1.25))).unwrap();
        update_point_field(
            &path,
            "Temperature",
            &PointField::Limits(Some(LimitsConfig {
                min: -10.0,
                max: 120.0,
            })),
        )
        .unwrap();
        update_point_field(&path, "Temperature", &PointField::SimulationEnabled(false)).unwrap();
        update_point_field(&path, "Temperature", &PointField::SimulationIntervalMs(500)).unwrap();
        let result =
            update_point_field(&path, "Temperature", &PointField::SimulationMax(150.0)).unwrap();

        let point = &result.config.points[0];
        assert_eq!(point.sample_interval_ms, Some(250));
        assert_eq!(point.deadband, Some(1.25));
        let limits = point.limits.unwrap();
        assert_eq!((limits.min, limits.max), (-10.0, 120.0));
        let simulation = point.simulation.as_ref().unwrap();
        assert!(!simulation.enabled);
        assert_eq!(simulation.interval_ms, 500);
        assert_eq!(simulation.max, 150.0);
        let edited = fs::read_to_string(&path).unwrap();
        assert!(edited.contains("limits = { min = -10.0, max = 120.0 }"));
        assert!(edited.contains("[points.simulation]"));

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn simulation_patch_creates_default_table_for_double_point() {
        let (directory, path) = write_base("auto-sim");
        let result =
            update_point_field(&path, "Pressure", &PointField::SimulationStep(2.0)).unwrap();

        assert!(result.changed);
        let simulation = result.config.points[1].simulation.as_ref().unwrap();
        assert!(simulation.enabled);
        assert_eq!(simulation.interval_ms, DEFAULT_SIMULATION_INTERVAL_MS);
        assert_eq!(simulation.step, 2.0);
        assert_eq!(simulation.min, DEFAULT_SIMULATION_MIN);
        assert_eq!(simulation.max, DEFAULT_SIMULATION_MAX);
        let edited = fs::read_to_string(&path).unwrap();
        assert!(edited.contains("[points.simulation]"));
        assert!(edited.contains("# 顶部注释必须保留"));

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn simulation_patch_rejected_for_non_double_point() {
        let (directory, path) = write_base("no-sim-bool");
        let error =
            update_point_field(&path, "PumpRunning", &PointField::SimulationStep(2.0)).unwrap_err();
        assert!(error.to_string().contains("仅 double"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), BASE);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn add_double_point_appends_entry_and_preserves_comments() {
        let (directory, path) = write_base("add");
        let result = add_double_point(&path, "Flow", "Process", None).unwrap();

        assert!(result.changed);
        assert_eq!(result.config.points.len(), 4);
        let added = result.config.points.last().unwrap();
        assert_eq!(added.id, "Flow");
        assert_eq!(added.parent, "Process");
        assert_eq!(added.browse_name, "Flow");
        assert_eq!(added.display_name, "Flow");
        assert_eq!(added.data_type, crate::points::PointDataType::Double);
        assert_eq!(added.access, PointAccess::ReadWrite);
        assert!(added.simulation.as_ref().unwrap().enabled);
        let edited = fs::read_to_string(&path).unwrap();
        assert!(edited.contains("# 顶部注释必须保留"));
        assert!(edited.contains("# 点位注释必须保留"));
        assert!(edited.contains(r#"id = "Temperature""#));
        assert!(directory.join("points.toml.bak").exists());

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn add_double_point_rejects_duplicate_id_and_unknown_parent() {
        let (directory, path) = write_base("add-invalid");
        let error = add_double_point(&path, "Temperature", "Process", None).unwrap_err();
        assert!(error.to_string().contains("已存在"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), BASE);

        let error = add_double_point(&path, "Flow", "Missing", None).unwrap_err();
        assert!(
            error.to_string().contains("Missing") || error.to_string().contains("父"),
            "{error:#}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), BASE);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn delete_point_removes_only_target_entry() {
        let (directory, path) = write_base("delete");
        let result = delete_point(&path, "PumpRunning").unwrap();

        assert!(result.changed);
        assert_eq!(result.config.points.len(), 2);
        let edited = fs::read_to_string(&path).unwrap();
        assert!(!edited.contains("PumpRunning"));
        assert!(edited.contains(r#"id = "Temperature""#));
        assert!(edited.contains(r#"id = "Pressure""#));
        assert!(edited.contains("# 点位注释必须保留"));
        assert_eq!(
            fs::read_to_string(directory.join("points.toml.bak")).unwrap(),
            BASE
        );

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn delete_point_rejects_unknown_id() {
        let (directory, path) = write_base("delete-unknown");
        let error = delete_point(&path, "Missing").unwrap_err();
        assert!(error.to_string().contains("找不到点位"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), BASE);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn invalid_result_is_rejected_without_touching_file() {
        let (directory, path) = write_base("invalid");
        // read_only 点位写 write_roles 校验不通过？用空 display_name 必然不通过。
        let error = update_point_field(&path, "Temperature", &PointField::DisplayName("  ".into()))
            .unwrap_err();
        assert!(error.to_string().contains("display_name"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), BASE);
        assert!(!directory.join("points.toml.bak").exists());

        // 校验器拒绝的写入：只配 engineering_unit_id 不配工程单位会被拦截。
        let edited_before = fs::read_to_string(&path).unwrap();
        let error =
            update_point_field(&path, "Pressure", &PointField::EngineeringUnitId(Some(123)))
                .unwrap_err();
        assert!(error.to_string().contains("engineering_unit_id"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), edited_before);
        assert!(!directory.join("points.toml.bak").exists());

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn unknown_point_is_rejected() {
        let (directory, path) = write_base("unknown");
        let error =
            update_point_field(&path, "Missing", &PointField::DisplayName("x".into())).unwrap_err();
        assert!(error.to_string().contains("找不到点位"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), BASE);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn updates_engineering_range_and_write_limits_and_migrates_legacy_limits() {
        let (directory, path) = write_base("ranges");

        // Temperature 使用旧 limits = {0, 100}：编辑新字段时先等值迁移为两个新字段，
        // 保留未编辑字段的旧语义，再应用本次修改。
        let result = update_point_field(
            &path,
            "Temperature",
            &PointField::EngineeringRange(Some(EngineeringRange::new(0.0, 200.0))),
        )
        .unwrap();
        let point = &result.config.points[0];
        assert!(!point.uses_legacy_limits(), "编辑新字段后应移除旧 limits");
        assert_eq!(
            point.effective_engineering_range(),
            Some(EngineeringRange::new(0.0, 200.0))
        );
        assert_eq!(
            point.effective_write_limits(),
            Some(WriteLimits::new(0.0, 100.0)),
            "未编辑的写入限制必须保留旧 limits 的值"
        );
        let edited = fs::read_to_string(&path).unwrap();
        assert!(edited.contains("engineering_range"));
        assert!(edited.contains("write_limits"));
        assert!(!edited.contains("\nlimits = {"));

        let result = update_point_field(
            &path,
            "Temperature",
            &PointField::WriteLimits(Some(WriteLimits::new(0.0, 150.0))),
        )
        .unwrap();
        let point = &result.config.points[0];
        assert_eq!(
            point.effective_engineering_range(),
            Some(EngineeringRange::new(0.0, 200.0))
        );
        assert_eq!(
            point.effective_write_limits(),
            Some(WriteLimits::new(0.0, 150.0))
        );

        // 清除工程量程不影响写入限制。
        let result =
            update_point_field(&path, "Temperature", &PointField::EngineeringRange(None)).unwrap();
        let point = &result.config.points[0];
        assert_eq!(point.effective_engineering_range(), None);
        assert_eq!(
            point.effective_write_limits(),
            Some(WriteLimits::new(0.0, 150.0))
        );

        // 普通点位直接写入新字段并支持清空。
        update_point_field(
            &path,
            "Pressure",
            &PointField::WriteLimits(Some(WriteLimits::new(0.0, 10.0))),
        )
        .unwrap();
        let result = update_point_field(&path, "Pressure", &PointField::WriteLimits(None)).unwrap();
        assert_eq!(result.config.points[1].effective_write_limits(), None);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn replace_views_adds_updates_deletes_and_validates() {
        let (directory, path) = write_base("views");
        let initial = format!(
            "{BASE}\n# View 注释必须保留\n[[views]]\nid = \"DataAccess\"\ndisplay_name = \"Data Access\"\nnodes = [\"Temperature\"]\n"
        );
        fs::write(&path, &initial).unwrap();

        let mut data_access = ViewConfig {
            id: "DataAccess".into(),
            namespace: None,
            browse_name: Some("DataAccess".into()),
            display_name: "Data Access".into(),
            description: Some("常用点位".into()),
            nodes: vec!["Temperature".into(), "Pressure".into()],
        };
        let alarm = ViewConfig {
            id: "Alarm".into(),
            namespace: Some("urn:dtsp:opcua:lab".into()),
            browse_name: None,
            display_name: "Alarm".into(),
            description: None,
            nodes: vec!["PumpRunning".into()],
        };
        let result = replace_views(&path, &[data_access.clone(), alarm.clone()]).unwrap();
        assert!(result.changed);
        assert_eq!(result.backup, Some(directory.join("points.toml.bak")));
        assert_eq!(result.config.views.len(), 2);
        assert_eq!(result.config.views[0], data_access);
        assert_eq!(result.config.views[1], alarm);
        let edited = fs::read_to_string(&path).unwrap();
        assert!(edited.contains("# View 注释必须保留"));
        assert!(edited.contains("description = \"常用点位\""));
        assert!(edited.contains("id = \"Alarm\""));

        fs::remove_file(directory.join("points.toml.bak")).unwrap();
        let unchanged = replace_views(&path, &[data_access.clone(), alarm.clone()]).unwrap();
        assert!(!unchanged.changed);
        assert_eq!(unchanged.backup, None);
        assert!(!directory.join("points.toml.bak").exists());

        // 删除 DataAccess，仅保留 Alarm。
        data_access.nodes = vec!["Temperature".into()];
        let deleted = replace_views(&path, std::slice::from_ref(&alarm)).unwrap();
        assert_eq!(deleted.config.views, vec![alarm.clone()]);
        let edited = fs::read_to_string(&path).unwrap();
        assert!(!edited.contains("id = \"DataAccess\""));
        assert!(edited.contains("# 顶部注释必须保留"));

        // 不存在的目标在写前校验阶段拒绝，原文件保持不变。
        let before_invalid = fs::read_to_string(&path).unwrap();
        let invalid = ViewConfig {
            id: "Broken".into(),
            namespace: None,
            browse_name: None,
            display_name: "Broken".into(),
            description: None,
            nodes: vec!["Missing".into()],
        };
        let error = replace_views(&path, &[alarm, invalid]).unwrap_err();
        assert!(
            error.to_string().contains("does not exist") || error.to_string().contains("不存在")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), before_invalid);

        let _ = fs::remove_dir_all(directory);
    }
}
