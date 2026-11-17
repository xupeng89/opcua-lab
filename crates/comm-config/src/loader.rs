use crate::model::AppConfig;
use anyhow::{Context, Result};
use std::{fs, path::Path};

use crate::points::PointsConfig;

pub fn load_config(path: impl AsRef<Path>) -> Result<AppConfig> {
    let path = path.as_ref();

    let content = fs::read_to_string(path)
        .with_context(|| format!("无法读取配置文件: {}", path.display()))?;

    let config: AppConfig =
        toml::from_str(&content).with_context(|| format!("TOML 解析失败: {}", path.display()))?;

    Ok(config)
}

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
