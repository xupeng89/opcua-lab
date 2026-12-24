//! 应用层 DTSP 接线边界。
//!
//! `comm-simulation` 提供 `DtspSource` / `DtspHandle` / `DtspWriteHandler`，不依赖
//! 具体 DTSP SDK；本模块负责把 DTSP 数据源装配到 `opcua-server`。
//!
//! 当前仓库不内置真实 DTSP SDK，因此默认写回处理器会明确拒绝写入并给出日志。
//! 接入真实 SDK 时，在应用集成边界用回调线程调用 `DtspHandle` 发布样本，并用
//! SDK 写接口实现 `DtspWriteHandler`；不要在上游 `comm-opcua` 里增加 DTSP 逻辑。

use anyhow::{Result, bail};
use comm_core::PointValue;
use comm_opcua::PointValueSource;
use comm_points::{DtspMapping, PointsConfig};
use comm_simulation::{DtspSource, DtspWriteError, DtspWriteHandler};

/// 未接入真实 DTSP SDK 时的写回 placeholder：明确拒绝，避免把客户端写入伪装成已下发。
struct UnboundDtspWriteHandler;

impl DtspWriteHandler for UnboundDtspWriteHandler {
    fn apply_write(
        &mut self,
        dtsp_id: &str,
        value: &PointValue,
    ) -> std::result::Result<(), DtspWriteError> {
        Err(DtspWriteError::new(format!(
            "opcua-server 未接入真实 DTSP 写回接口，拒绝下发 {dtsp_id}={value:?}"
        )))
    }
}

/// 构造 DTSP 数据源；要求点位配置至少存在一条合法的 `[points.dtsp]` 映射。
pub(crate) fn build_source(points: &PointsConfig) -> Result<Box<dyn PointValueSource + Send>> {
    let mapping = DtspMapping::from_points(points)
        .map_err(|error| anyhow::anyhow!("DTSP 映射配置无效: {error}"))?;
    if mapping.is_empty() {
        bail!("未配置 DTSP 映射点位：请在 points.toml 的目标点位下添加 [points.dtsp] id = \"...\"");
    }
    let (source, _handle) = DtspSource::new("DTSP", UnboundDtspWriteHandler);
    comm_core::log_out!(
        "[Source] DTSP 数据源已就绪：映射 {} 个点位；仓库未内置真实 DTSP SDK，接入时需在应用边界注入 DtspHandle 与 DtspWriteHandler，未接入时写回会被拒绝",
        mapping.len()
    );
    Ok(Box::new(source))
}
