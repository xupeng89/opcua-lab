//! 连接与地址映射视图：从整份配置里裁出 Modbus 采集需要的那部分。

use crate::codec::RegisterKind;
use anyhow::{Result, bail};
use comm_config::{AppConfig, ModbusRole};
use comm_points::{ModbusRawType, ModbusRegister, PointDataType, PointsConfig, WordOrder};
use std::path::Path;
use std::time::Duration;

/// 一条 Modbus Client 连接。
#[derive(Clone, Debug)]
pub struct ModbusConnection {
    pub id: String,
    /// `host:port`；配置里没写端口时补 502。
    pub endpoint: String,
    /// 该连接的缺省从站地址（点位上可覆盖）。
    pub unit_id: u8,
    pub poll_interval: Duration,
    pub timeout: Duration,
}

impl ModbusConnection {
    /// 采集端默认每 200ms 轮一次、单请求 1s 超时。
    pub fn poll_interval(&self) -> Duration {
        self.poll_interval
    }
}

/// 已启用的 Modbus Client 连接集合。
#[derive(Clone, Debug, Default)]
pub struct ModbusConnections {
    connections: Vec<ModbusConnection>,
}

impl ModbusConnections {
    pub fn from_config(app: &AppConfig) -> Self {
        Self {
            connections: app
                .connections
                .iter()
                .filter_map(|connection| match connection {
                    comm_config::ConnectionConfig::ModbusTcp {
                        id,
                        role: ModbusRole::Client,
                        enabled: true,
                        modbus_tcp,
                        ..
                    } => Some(ModbusConnection {
                        id: id.clone(),
                        endpoint: normalize_endpoint(&modbus_tcp.bind),
                        unit_id: modbus_tcp.unit_id,
                        poll_interval: Duration::from_millis(
                            modbus_tcp.poll_interval_ms.unwrap_or(200),
                        ),
                        timeout: Duration::from_millis(modbus_tcp.timeout_ms.unwrap_or(1000)),
                    }),
                    _ => None,
                })
                .collect(),
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let app = comm_config::load_config(path)?;
        comm_config::validate_config(&app)?;
        Ok(Self::from_config(&app))
    }

    pub fn iter(&self) -> impl Iterator<Item = &ModbusConnection> {
        self.connections.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.connections.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&ModbusConnection> {
        self.connections
            .iter()
            .find(|connection| connection.id == id)
    }
}

fn normalize_endpoint(bind: &str) -> String {
    let trimmed = bind.trim();
    // 只有主机名、没有端口时按标准端口补齐；IPv6 字面量用方括号形式。
    // 已带端口（`host:port` 或 `[v6]:port`）就原样用，否则按标准端口补齐。
    if trimmed.contains(':') && !trimmed.ends_with(':') && trimmed.matches(':').count() == 1
        || trimmed.contains("]:")
    {
        trimmed.to_owned()
    } else {
        format!("{trimmed}:502")
    }
}

/// 一个点位的 Modbus 采集绑定。
#[derive(Clone, Debug)]
pub struct PointBinding {
    pub point_id: String,
    pub unit_id: u8,
    pub kind: RegisterKind,
    pub address: u16,
    /// 寄存器原始编码。
    pub raw: ModbusRawType,
    pub word_order: WordOrder,
    /// 工程值 = 原始值 × scale + offset。
    pub scale: f64,
    pub offset: f64,
    /// 目标点位类型（解码后必须产出这个类型的 `PointValue`）。
    pub data_type: PointDataType,
}

impl PointBinding {
    /// 占用的寄存器/位数量。
    pub fn width(&self) -> u16 {
        if self.kind.is_bit() {
            1
        } else {
            self.raw.register_count()
        }
    }

    pub fn end(&self) -> u32 {
        u32::from(self.address) + u32::from(self.width())
    }
}

/// 一次批量读取：同从站、同寄存器区、地址相邻的一簇点位。
#[derive(Clone, Debug)]
pub struct ReadBlock {
    pub unit_id: u8,
    pub kind: RegisterKind,
    pub start: u16,
    pub count: u16,
    /// 属于这个块的点位（按 `address` 升序）。
    pub bindings: Vec<PointBinding>,
}

impl ReadBlock {
    /// 本块最后一个地址之后的位置（`start + count`）。
    pub fn end(&self) -> u32 {
        u32::from(self.start) + u32::from(self.count)
    }
}

/// 采集计划：把点位配置解析成绑定，再合并成批量读。
#[derive(Clone, Debug, Default)]
pub struct ModbusPlan {
    pub blocks: Vec<ReadBlock>,
    /// 因为缺 `modbus` 段而被跳过的点位数。
    pub skipped: usize,
}

/// 相邻寄存器合并的容差：间隔不超过这个数量的寄存器就拼进同一次请求。
const MERGE_GAP: u16 = 16;

impl ModbusPlan {
    pub fn from_points(points: &PointsConfig, default_unit: u8) -> Result<Self> {
        let mut bindings = Vec::new();
        let mut skipped = 0;

        for point in &points.points {
            let Some(modbus) = &point.modbus else {
                skipped += 1;
                continue;
            };
            if point.data_type == PointDataType::Struct {
                skipped += 1;
                continue;
            }

            let raw = modbus.raw.unwrap_or(match point.data_type {
                PointDataType::Boolean => ModbusRawType::Bool,
                PointDataType::Int32 | PointDataType::Enum => ModbusRawType::I32,
                _ => ModbusRawType::F32,
            });

            bindings.push(PointBinding {
                point_id: point.id.clone(),
                unit_id: modbus.unit_id.unwrap_or(default_unit),
                kind: register_kind(modbus.register),
                address: modbus.address,
                raw,
                word_order: modbus.word_order,
                scale: modbus.scale.unwrap_or(1.0),
                offset: modbus.offset.unwrap_or(0.0),
                data_type: point.data_type,
            });
        }

        // 按「从站 → 寄存器区 → 地址」排序，相邻的才能合并成批量读。
        bindings.sort_by(|a, b| {
            (a.unit_id, a.kind, a.address)
                .cmp(&(b.unit_id, b.kind, b.address))
                .then_with(|| a.point_id.cmp(&b.point_id))
        });

        let blocks = group_blocks(bindings)?;
        Ok(Self { blocks, skipped })
    }

    /// 参与采集的点位数。
    pub fn bound_points(&self) -> usize {
        self.blocks.iter().map(|block| block.bindings.len()).sum()
    }
}

fn register_kind(register: ModbusRegister) -> RegisterKind {
    match register {
        ModbusRegister::Coil => RegisterKind::Coil,
        ModbusRegister::Discrete => RegisterKind::Discrete,
        ModbusRegister::Holding => RegisterKind::Holding,
        ModbusRegister::Input => RegisterKind::Input,
    }
}

fn group_blocks(bindings: Vec<PointBinding>) -> Result<Vec<ReadBlock>> {
    let mut blocks: Vec<ReadBlock> = Vec::new();

    for binding in bindings {
        let width = binding.width();
        if let Some(last) = blocks.last_mut() {
            let same_target = last.unit_id == binding.unit_id && last.kind == binding.kind;
            let gap = u32::from(binding.address) as i64 - last.end() as i64;
            let limit = if last.kind.is_bit() {
                crate::codec::MAX_READ_BITS
            } else {
                crate::codec::MAX_READ_REGISTERS
            };
            let merged_end = u32::from(binding.address) + u32::from(width);
            let merged_count = merged_end.saturating_sub(u32::from(last.start)) as u16;

            if same_target && gap >= 0 && gap <= i64::from(MERGE_GAP) && merged_count <= limit {
                // 中间的空洞由从站一起返回，解码时按各自地址取偏移。
                last.count = merged_count;
                last.bindings.push(binding);
                continue;
            }
        }

        if width == 0 {
            bail!("点位 {} 的寄存器宽度为 0", binding.point_id);
        }
        blocks.push(ReadBlock {
            unit_id: binding.unit_id,
            kind: binding.kind,
            start: binding.address,
            count: width,
            bindings: vec![binding],
        });
    }

    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::{ModbusConnections, ModbusPlan};
    use comm_config::{AppConfig, ApplicationConfig, ConnectionConfig, ModbusConfig, ModbusRole};
    use comm_points::{ModbusRawType, PointDataType, PointsConfig};

    fn app(role: ModbusRole, bind: &str, enabled: bool) -> AppConfig {
        AppConfig {
            application: ApplicationConfig {
                name: "test".into(),
                config_version: 1,
            },
            connections: vec![ConnectionConfig::ModbusTcp {
                id: "plc".into(),
                role,
                enabled,
                group: None,
                modbus_tcp: ModbusConfig {
                    bind: bind.into(),
                    unit_id: 1,
                    poll_interval_ms: Some(100),
                    timeout_ms: Some(500),
                },
            }],
        }
    }

    #[test]
    fn endpoint_gets_default_port_and_only_client_role_is_kept() {
        let connections =
            ModbusConnections::from_config(&app(ModbusRole::Client, "10.0.0.5", true));
        let connection = connections.get("plc").expect("应保留 client 连接");
        assert_eq!(connection.endpoint, "10.0.0.5:502");
        assert_eq!(connection.poll_interval.as_millis(), 100);
        assert_eq!(connection.timeout.as_millis(), 500);

        let with_port =
            ModbusConnections::from_config(&app(ModbusRole::Client, "10.0.0.5:1502", true));
        assert_eq!(with_port.get("plc").unwrap().endpoint, "10.0.0.5:1502");

        // server 角色不进采集视图，disabled 也不进。
        assert!(
            ModbusConnections::from_config(&app(ModbusRole::Server, "0.0.0.0:502", true))
                .is_empty()
        );
        assert!(
            ModbusConnections::from_config(&app(ModbusRole::Client, "10.0.0.5", false)).is_empty()
        );
    }

    fn points(toml_text: &str) -> PointsConfig {
        toml::from_str(toml_text).expect("点位配置解析失败")
    }

    const OBJECT: &str = r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"
"#;

    #[test]
    fn adjacent_registers_are_merged_into_one_block() {
        let config = points(&format!(
            r#"{OBJECT}
[[points]]
id = "A"
parent = "Process"
browse_name = "A"
display_name = "A"
data_type = "double"
access = "read_only"
[points.modbus]
address = 100

[[points]]
id = "B"
parent = "Process"
browse_name = "B"
display_name = "B"
data_type = "double"
access = "read_only"
[points.modbus]
address = 102
"#
        ));

        let plan = ModbusPlan::from_points(&config, 1).unwrap();
        assert_eq!(plan.blocks.len(), 1, "相邻 f32 应合并成一个块");
        let block = &plan.blocks[0];
        assert_eq!(block.start, 100);
        assert_eq!(block.count, 4, "两个 f32 共 4 个寄存器");
        assert_eq!(plan.bound_points(), 2);
    }

    #[test]
    fn far_apart_registers_stay_separate() {
        let config = points(&format!(
            r#"{OBJECT}
[[points]]
id = "A"
parent = "Process"
browse_name = "A"
display_name = "A"
data_type = "int32"
access = "read_only"
[points.modbus]
address = 0

[[points]]
id = "B"
parent = "Process"
browse_name = "B"
display_name = "B"
data_type = "int32"
access = "read_only"
[points.modbus]
address = 200
"#
        ));

        let plan = ModbusPlan::from_points(&config, 1).unwrap();
        assert_eq!(plan.blocks.len(), 2);
        assert!(plan.blocks.iter().all(|block| block.count == 2));
    }

    #[test]
    fn points_without_modbus_section_are_skipped() {
        let config = points(&format!(
            r#"{OBJECT}
[[points]]
id = "A"
parent = "Process"
browse_name = "A"
display_name = "A"
data_type = "double"
access = "read_only"
"#
        ));
        let plan = ModbusPlan::from_points(&config, 1).unwrap();
        assert!(plan.blocks.is_empty());
        assert_eq!(plan.skipped, 1);
    }

    #[test]
    fn enum_point_binds_as_i32_register() {
        let config = points(&format!(
            r#"{OBJECT}
[[enums]]
id = "ProcessMode"
display_name = "模式"
variants = [
  {{ name = "Idle", value = 0 }},
  {{ name = "Running", value = 1 }},
]

[[points]]
id = "Mode"
parent = "Process"
browse_name = "Mode"
display_name = "模式"
data_type = "enum"
enum_type = "ProcessMode"
access = "read_write"
[points.modbus]
address = 100
"#
        ));
        let plan = ModbusPlan::from_points(&config, 1).unwrap();
        assert_eq!(plan.skipped, 0);
        assert_eq!(plan.blocks.len(), 1);
        let block = &plan.blocks[0];
        assert_eq!(block.start, 100);
        assert_eq!(block.count, 2, "枚举按 int32 占 2 个寄存器");
        assert_eq!(block.bindings[0].raw, ModbusRawType::I32);
        assert_eq!(block.bindings[0].data_type, PointDataType::Enum);
    }

    #[test]
    fn coil_and_holding_blocks_never_mix() {
        let config = points(&format!(
            r#"{OBJECT}
[[points]]
id = "Bit"
parent = "Process"
browse_name = "Bit"
display_name = "Bit"
data_type = "boolean"
access = "read_only"
[points.modbus]
register = "coil"
address = 5

[[points]]
id = "Word"
parent = "Process"
browse_name = "Word"
display_name = "Word"
data_type = "double"
access = "read_only"
[points.modbus]
address = 5
"#
        ));
        let plan = ModbusPlan::from_points(&config, 1).unwrap();
        assert_eq!(plan.blocks.len(), 2, "位区与字区必须分开读");
    }
}
