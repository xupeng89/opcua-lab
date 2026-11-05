use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointsConfig {
    #[serde(default)]
    pub objects: Vec<ObjectConfig>,

    #[serde(default)]
    pub points: Vec<PointConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectConfig {
    pub id: String,
    /// 父对象 ID；缺省时挂在标准 ObjectsFolder 下。
    #[serde(default)]
    pub parent: Option<String>,
    pub browse_name: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointConfig {
    pub id: String,
    pub parent: String,
    pub browse_name: String,
    pub display_name: String,
    pub data_type: PointDataType,
    pub initial_value: toml::Value,
    pub access: PointAccess,
    /// 允许读取该点位的角色；缺省表示所有已登录用户可读。
    #[serde(default)]
    pub read_roles: Option<Vec<String>>,
    /// 允许写入该点位的角色；缺省表示所有已登录用户可写（仍受 access=read_only 限制）。
    #[serde(default)]
    pub write_roles: Option<Vec<String>>,
    pub simulation: Option<SimulationConfig>,
    /// 外部写入范围；缺省时回退到 simulation 的 min/max（兼容旧配置）。
    pub limits: Option<LimitsConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointDataType {
    Boolean,
    Int32,
    Int64,
    Double,
    String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointAccess {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimulationConfig {
    pub enabled: bool,
    pub interval_ms: u64,
    pub mode: SimulationMode,
    pub step: f64,
    pub min: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimulationMode {
    Increment,
}

/// 工艺限值：与 simulation 的仿真区间独立，当前用于 Double 外部写入校验。
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    pub min: f64,
    pub max: f64,
}
