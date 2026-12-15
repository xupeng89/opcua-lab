//! 点位注册表同步：热重载时校验兼容性，并把配置落到 `PointStore`。
//!
//! 点位数据类型变化无法在运行中迁移，直接拒绝；其余点位只刷新 metadata、保留当前值，
//! 避免重载把业务状态冲掉。Methods 节点随整代 Server 重建，配置变更随点位重载一起生效。

use anyhow::{Context, Result};
use comm_config::{PointAccess, PointsConfig};
use comm_core::{PointError, PointMetadata, PointStore};

use super::values::{point_initial_value, write_limits};

/// 已有点位的数据类型变化无法在运行中平滑迁移，拒绝本次更新并保留旧配置。
pub(crate) fn ensure_compatible_points(current: &PointsConfig, next: &PointsConfig) -> Result<()> {
    for point in &next.points {
        if let Some(old) = current.points.iter().find(|old| old.id == point.id)
            && old.data_type != point.data_type
        {
            anyhow::bail!("点位 {} 数据类型变化需要重启进程", point.id);
        }
    }
    Ok(())
}
/// 把点位配置同步到 PointStore：新点位注册初始值，已有点位保留当前值，只刷新 metadata。
pub(crate) fn apply_points_store(store: &PointStore, points: &PointsConfig) -> Result<()> {
    for point in &points.points {
        if let Err(err) = store.get(&point.id) {
            if !matches!(err, PointError::NotFound(_)) {
                return Err(err.into());
            }

            let initial_value = point_initial_value(point, &points.enums, &points.struct_types)
                .with_context(|| format!("点位 {} 初始值错误", point.id))?;
            store.register(point.id.clone(), initial_value)?;
        }

        let (min, max) = write_limits(point);
        store.register_metadata(
            point.id.clone(),
            PointMetadata {
                writable: matches!(point.access, PointAccess::ReadWrite),
                min,
                max,
            },
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(method: &str, point_type: &str) -> PointsConfig {
        let text = format!(
            r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Counter"
parent = "Process"
browse_name = "Counter"
display_name = "Counter"
data_type = "{point_type}"
initial_value = 0
access = "read_write"

[[methods]]
id = "{method}"
display_name = "{method}"
parent = "Process"
role = "operator"
target = "Counter"
value = 0
"#
        );
        toml::from_str(&text).expect("测试配置应可解析")
    }

    #[test]
    fn method_changes_are_allowed_without_restart() {
        let current = config("Reset", "int64");
        let next = config("ResetAll", "int64");
        ensure_compatible_points(&current, &next).expect("Methods 变更应允许热重载");
    }

    #[test]
    fn point_type_changes_are_still_rejected() {
        let current = config("Reset", "int64");
        let next = config("Reset", "double");
        let err = ensure_compatible_points(&current, &next).expect_err("类型变化必须拒绝");
        assert!(err.to_string().contains("数据类型变化"));
    }
}
