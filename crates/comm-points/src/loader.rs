//! 点位配置加载：读取 `points.toml` 并展开结构体点位。
//!
//! 连接/安全/启动等应用配置的加载留在 `comm-config`。

use crate::points::PointsConfig;
use anyhow::{Context, Result};
use std::{fs, path::Path};

/// 读取并解析点位配置文件，随后展开 `data_type = "struct"` 的语法糖。
pub fn load_points(path: impl AsRef<Path>) -> Result<PointsConfig> {
    let path = path.as_ref();

    let content = fs::read_to_string(path)
        .with_context(|| format!("无法读取点位配置: {}", path.display()))?;

    let points: PointsConfig = toml::from_str(&content)
        .with_context(|| format!("点位配置解析失败: {}", path.display()))?;

    warn_legacy_limits(&points);

    // 结构体点位在这里展开成对象 + 子点位；下游各层只处理普通点位。
    points
        .expand_structs()
        .map_err(|message| anyhow::anyhow!("{}: {message}", path.display()))
}

/// 旧 `[points.limits]` 兼容警告：不改变语义（同时映射为量程与写入限制），只提示迁移。
fn warn_legacy_limits(points: &PointsConfig) {
    use std::io::Write as _;
    let mut warnings = Vec::new();
    for point in &points.points {
        if point.uses_legacy_limits() {
            warnings.push(format!(
                "点位 {} 使用已弃用的 [points.limits]，已同时映射为 engineering_range 与 write_limits；建议迁移为新字段",
                point.id
            ));
        }
        if let Some(fields) = &point.struct_fields {
            for field in &fields.fields {
                if field.limits.is_some() {
                    warnings.push(format!(
                        "点位 {}.{} 使用已弃用的 limits，已同时映射为 engineering_range 与 write_limits；建议迁移为新字段",
                        point.id, field.id
                    ));
                }
            }
        }
    }
    for warning in warnings {
        let _ = writeln!(std::io::stderr(), "[Config] 警告: {warning}");
    }
}

/// 读取并解析点位配置，但**不展开**结构体点位。
///
/// 供 TUI 查看/编辑使用：界面需要看到用户手写的 `data_type = "struct"` 原始
/// `[[points]]` 条目，而不是展开后的子点位。
pub fn load_points_raw(path: impl AsRef<Path>) -> Result<PointsConfig> {
    let path = path.as_ref();

    let content = fs::read_to_string(path)
        .with_context(|| format!("无法读取点位配置: {}", path.display()))?;

    toml::from_str(&content).with_context(|| format!("点位配置解析失败: {}", path.display()))
}
