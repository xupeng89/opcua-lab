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

    // 结构体点位在这里展开成对象 + 子点位；下游各层只处理普通点位。
    points
        .expand_structs()
        .map_err(|message| anyhow::anyhow!("{}: {message}", path.display()))
}
