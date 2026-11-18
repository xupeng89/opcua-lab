//! Modbus TCP 采集适配器：把 PLC 寄存器接进统一的点位模型。
//!
//! 与 `comm-opcua` / `comm-mqtt` 平级：只依赖 `comm-core`（点位与数据源抽象）
//! 和 `comm-config`（配置 DTO），不依赖 OPC UA 协议层。
//!
//! # 怎么用
//!
//! ```no_run
//! use comm_modbus::{ModbusConnections, ModbusSource};
//! use comm_core::source::PointValueSource;
//! use std::path::Path;
//!
//! # fn demo() -> anyhow::Result<()> {
//! let connections = ModbusConnections::load(Path::new("config/server.toml"))?;
//! for connection in connections.iter() {
//!     // ModbusSource 实现了 PointValueSource，交给 run_server_with_source 即可。
//!     let source: Box<dyn PointValueSource + Send> =
//!         Box::new(ModbusSource::from_connection(connection));
//!     let _ = source;
//! }
//! # Ok(()) }
//! ```
//!
//! 实际接入走 `comm_opcua::run_server_with_source`：把 `ModbusSource` 作为
//! 数据源传进去，OPC UA 侧照常对外提供点位，采集侧换成 Modbus 轮询。
//!
//! # 配置
//!
//! 连接（`config/server.toml`）：
//!
//! ```toml
//! [[connections]]
//! id = "plc"
//! protocol = "modbus_tcp"
//! role = "client"
//! enabled = true
//!
//! [connections.modbus_tcp]
//! bind = "192.168.1.10:502"   # client 角色下是从站地址
//! unit_id = 1
//! poll_interval_ms = 200
//! timeout_ms = 1000
//! ```
//!
//! 点位（`config/points.toml`）：
//!
//! ```toml
//! [points.modbus]
//! register = "holding"   # holding | input | coil | discrete
//! address = 100          # 0 起算，不要写 40001
//! raw = "f32"            # u16 | i16 | u32 | i32 | f32 | bool
//! scale = 1.0
//! offset = 0.0
//! word_order = "big"     # 32 位跨寄存器时的高低位顺序
//! ```
//!
//! 地址合并：同从站、同寄存器区、间隔 ≤ 16 个寄存器的点位会被拼进同一次读请求，
//! 500 个离散点位不会变成 500 条报文。

pub mod client;
pub mod codec;
pub mod config;
pub mod source;

pub use client::ModbusClient;
pub use codec::{ReadResult, RegisterKind};
pub use config::{ModbusConnection, ModbusConnections, ModbusPlan, PointBinding, ReadBlock};
pub use source::ModbusSource;
