//! 点位注册表同步：热重载时校验兼容性，并把配置落到 `PointStore`。
//!
//! 两条规则分开：数据类型变化无法在运行中迁移，直接拒绝；其余点位只刷新 metadata、
//! 保留当前值，避免重载把业务状态冲掉。

use anyhow::{Context, Result};
use comm_config::{PointAccess, PointsConfig};
use comm_core::{PointError, PointMetadata, PointStore};

use super::values::{point_initial_value, write_limits};

/// 已有点位的数据类型变化无法在运行中平滑迁移，拒绝本次更新并保留旧配置。
pub(crate) fn ensure_compatible_points(current: &PointsConfig, next: &PointsConfig) -> Result<()> {
    // 方法节点在启动时一次性注册，无法像点位变量那样热替换；任何签名/动作变化
    // 都要求重启，避免配置热重载后客户端看到旧方法却按新配置调用。
    anyhow::ensure!(
        current.methods == next.methods,
        "Methods 配置变化需要重启进程"
    );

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

            let initial_value = point_initial_value(point)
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
