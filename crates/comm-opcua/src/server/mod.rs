//! OPC UA Server 生命周期入口。
//!
//! 目录按职责拆分：
//! - `builder`：安全策略、证书与多实例装配；
//! - `address_space`：命名空间、诊断节点与点位变量（唯一 `'static` 回调区）；
//! - `node_registry`：热重载的点位兼容性校验与 `PointStore` 同步；
//! - `lifecycle`：按代运行、配置变更重建；
//! - `values` / `diagnostics` / `reload`：纯转换、内部诊断节点、文件指纹。
//!
//! 对外入口是 [`run_server`]；需要替换模拟数据源时用 [`run_server_with_source`]。

mod address_space;
mod builder;
mod diagnostics;
mod events;
pub(crate) mod history;
mod hot_update;
mod lds_server;
mod lifecycle;
mod methods;
mod node_registry;
mod reload;
mod simulation;
mod values;

#[cfg(test)]
mod integration_test;

pub use comm_core::source::{CollectorHandle, CollectorSource, CollectorStats};
pub use lds_server::LdsServer;
pub use lifecycle::{run_server, run_server_with_source};
pub use simulation::{
    PointUpdateSink, PointValueSource, PointValueUpdate, SimulationSource, SourceRuntimeContext,
    StaticSource,
};

#[cfg(test)]
mod tests {
    use super::values::write_limits;
    use comm_config::PointsConfig;

    fn point_with(extra: &str) -> comm_config::PointConfig {
        let config: PointsConfig = toml::from_str(&format!(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
{extra}
"#
        ))
        .expect("测试 TOML 解析失败");

        config.points.into_iter().next().unwrap()
    }

    #[test]
    fn limits_override_simulation_bounds() {
        let point = point_with(
            r#"[points.simulation]
enabled = false
interval_ms = 1000
mode = "increment"
step = 0.5
min = 25.0
max = 40.0

[points.limits]
min = 0.0
max = 100.0"#,
        );

        assert_eq!(write_limits(&point), (Some(0.0), Some(100.0)));
    }

    #[test]
    fn simulation_bounds_are_the_fallback() {
        let point = point_with(
            r#"[points.simulation]
enabled = false
interval_ms = 1000
mode = "increment"
step = 0.5
min = 25.0
max = 40.0"#,
        );

        assert_eq!(write_limits(&point), (Some(25.0), Some(40.0)));
    }

    #[test]
    fn point_without_limits_has_no_write_range() {
        assert_eq!(write_limits(&point_with("")), (None, None));
    }
}
