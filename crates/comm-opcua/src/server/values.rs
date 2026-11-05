//! 配置 → UA 数据的纯转换：写入范围、初始值、DataType 节点 ID。
//!
//! 不依赖 Server 实例与回调，可独立测试。

use anyhow::{Context, Result};
use comm_config::{PointConfig, PointDataType};
use comm_core::PointValue;
use open62541::ua;
use open62541_sys::{
    UA_NS0ID_BOOLEAN, UA_NS0ID_DOUBLE, UA_NS0ID_INT32, UA_NS0ID_INT64, UA_NS0ID_STRING,
};

/// 外部写入范围优先取 limits；未配置时回退到 simulation 的 min/max（兼容旧配置）。
pub(crate) fn write_limits(point: &PointConfig) -> (Option<f64>, Option<f64>) {
    point
        .limits
        .as_ref()
        .map(|limits| (Some(limits.min), Some(limits.max)))
        .or_else(|| {
            point
                .simulation
                .as_ref()
                .map(|simulation| (Some(simulation.min), Some(simulation.max)))
        })
        .unwrap_or((None, None))
}

pub(crate) fn point_initial_value(point: &PointConfig) -> Result<PointValue> {
    let value = &point.initial_value;

    let result = match point.data_type {
        PointDataType::Boolean => {
            PointValue::Boolean(value.as_bool().context("Boolean 初始值必须为 true/false")?)
        }

        PointDataType::Int32 => {
            let n = value.as_integer().context("Int32 初始值必须为整数")?;
            PointValue::Int32(i32::try_from(n)?)
        }

        PointDataType::Int64 => {
            let n = value.as_integer().context("Int64 初始值必须为整数")?;
            PointValue::Int64(n)
        }

        PointDataType::Double => {
            let n = value
                .as_float()
                .or_else(|| value.as_integer().map(|n| n as f64))
                .context("Double 初始值必须为数字")?;

            anyhow::ensure!(n.is_finite(), "Double 初始值不能是 NaN/Infinity");
            PointValue::Double(n)
        }

        PointDataType::String => PointValue::String(
            value
                .as_str()
                .context("String 初始值必须为字符串")?
                .to_owned(),
        ),
    };

    Ok(result)
}

pub(crate) fn point_ua_data_type(data_type: PointDataType) -> ua::NodeId {
    let id = match data_type {
        PointDataType::Boolean => UA_NS0ID_BOOLEAN,
        PointDataType::Int32 => UA_NS0ID_INT32,
        PointDataType::Int64 => UA_NS0ID_INT64,
        PointDataType::Double => UA_NS0ID_DOUBLE,
        PointDataType::String => UA_NS0ID_STRING,
    };

    ua::NodeId::ns0(id)
}
