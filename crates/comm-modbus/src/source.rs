//! Modbus 采集数据源：按周期批量读寄存器，解码成点位值推给生命周期。
//!
//! 两层节流，别混在一起：
//! - **这里是采集层**：`poll_interval`（缺省 200ms）决定多久读一次从站；
//! - **下游是合并层**：`CollectorSource` / 生命周期按自己的节拍把值写进 `PointStore`。
//!
//! 读失败不逐点位报错：同一个块里的点位一起降 `Bad` 并沿用上次的值。PLC 断链时
//! 会整片失败，逐条打日志只会把日志刷爆，真正的信号是「质量变成 Bad」。

use crate::client::ModbusClient;
use crate::codec::ReadResult;
use crate::config::{ModbusConnection, ModbusPlan, PointBinding, ReadBlock};
use anyhow::{Context, Result, bail};
use comm_config::{ModbusRawType, PointDataType, WordOrder};
use comm_core::source::{
    PointUpdateSink, PointValueSource, PointValueUpdate, SourceRuntimeContext,
};
use comm_core::{PointQuality, PointValue};
use std::{thread, time::Duration};

/// Modbus 采集数据源。
pub struct ModbusSource {
    name: String,
    endpoint: String,
    unit_id: u8,
    poll_interval: Duration,
    timeout: Duration,
}

impl ModbusSource {
    pub fn new(
        name: impl Into<String>,
        endpoint: impl Into<String>,
        unit_id: u8,
        poll_interval: Duration,
        timeout: Duration,
    ) -> Self {
        Self {
            name: name.into(),
            endpoint: endpoint.into(),
            unit_id,
            poll_interval,
            timeout,
        }
    }

    pub fn from_connection(connection: &ModbusConnection) -> Self {
        Self::new(
            format!("Modbus:{}", connection.id),
            connection.endpoint.clone(),
            connection.unit_id,
            connection.poll_interval,
            connection.timeout,
        )
    }
}

impl PointValueSource for ModbusSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn run(&mut self, context: &SourceRuntimeContext, sink: &mut PointUpdateSink) {
        let mut client = ModbusClient::new(self.endpoint.clone(), self.timeout);
        let mut plan = ModbusPlan::default();
        let mut plan_generation = None;
        let mut rounds = 0u64;

        while !context.is_shutdown() {
            let generation = context.generation();
            if plan_generation != Some(generation) {
                let result = {
                    let points = context.points();
                    ModbusPlan::from_points(&points, self.unit_id)
                };
                match result {
                    Ok(next) => {
                        comm_core::log_out!(
                            "[{}] 采集计划: {} 个点位 / {} 个读块（跳过 {} 个未配 modbus 的点位）",
                            self.name,
                            next.bound_points(),
                            next.blocks.len(),
                            next.skipped
                        );
                        plan = next;
                        plan_generation = Some(generation);
                    }
                    Err(error) => {
                        comm_core::log_err!("[{}] 采集计划构建失败: {error:#}", self.name);
                        plan = ModbusPlan::default();
                        plan_generation = Some(generation);
                    }
                }
            }

            if plan.blocks.is_empty() {
                thread::sleep(self.poll_interval);
                continue;
            }

            rounds += 1;
            for block in &plan.blocks {
                if context.is_shutdown() {
                    return;
                }
                match read_block(&mut client, block) {
                    Ok(values) => {
                        if !publish_block(&values, block, sink) {
                            return;
                        }
                    }
                    Err(error) => {
                        comm_core::log_err!("[{}] 读块失败: {error:#}", self.name);
                        if !degrade_block(block, context, sink) {
                            return;
                        }
                    }
                }
            }

            if rounds.is_multiple_of(50) {
                comm_core::log_out!(
                    "[{}] 已采集 {rounds} 轮，块数 {}",
                    self.name,
                    plan.blocks.len()
                );
            }

            thread::sleep(self.poll_interval);
        }
    }
}

fn read_block(client: &mut ModbusClient, block: &ReadBlock) -> Result<BlockValues> {
    match client.read(block.unit_id, block.kind, block.start, block.count)? {
        ReadResult::Words(words) => {
            if words.len() < block.count as usize {
                bail!(
                    "从站返回寄存器不足（期望 {}，实际 {}）",
                    block.count,
                    words.len()
                );
            }
            Ok(BlockValues::Words(words))
        }
        ReadResult::Bits(bits) => {
            if bits.len() < block.count as usize {
                bail!(
                    "从站返回位不足（期望 {}，实际 {}）",
                    block.count,
                    bits.len()
                );
            }
            Ok(BlockValues::Bits(bits))
        }
    }
}

pub(crate) enum BlockValues {
    Words(Vec<u16>),
    Bits(Vec<bool>),
}

fn publish_block(values: &BlockValues, block: &ReadBlock, sink: &mut PointUpdateSink) -> bool {
    // 字区返回 Words、位区返回 Bits；若从站回了另一种，说明寄存器区配置错了。
    let mismatched = matches!(
        (values, block.kind.is_bit()),
        (BlockValues::Words(_), true) | (BlockValues::Bits(_), false)
    );
    if mismatched {
        comm_core::log_err!(
            "[Modbus] 读块 {}(0x{:02x} @{}) 返回的数据形态与寄存器区不符",
            block.kind.as_str(),
            block.kind.read_function(),
            block.start
        );
        return true;
    }

    for binding in &block.bindings {
        let offset = (u32::from(binding.address) - u32::from(block.start)) as usize;
        match decode_binding(binding, offset, values) {
            Ok(value) => {
                if !sink.send(PointValueUpdate::new(binding.point_id.clone(), value)) {
                    return false;
                }
            }
            Err(error) => {
                comm_core::log_err!("[Modbus] {} 解码失败: {error:#}", binding.point_id);
                if !sink.send(PointValueUpdate::with_quality(
                    binding.point_id.clone(),
                    PointValue::Double(0.0),
                    PointQuality::Bad,
                )) {
                    return false;
                }
            }
        }
    }
    true
}

fn degrade_block(
    block: &ReadBlock,
    context: &SourceRuntimeContext,
    sink: &mut PointUpdateSink,
) -> bool {
    for binding in &block.bindings {
        // 沿用上次的值，只把质量降为 Bad：上层看到的是「值还在，但已不可信」。
        let previous = match context.store().get(&binding.point_id) {
            Ok(state) => state.value,
            Err(_) => continue,
        };
        if !sink.send(PointValueUpdate::degraded(
            binding.point_id.clone(),
            previous,
        )) {
            return false;
        }
    }
    true
}

/// 从一个块的原始数据里取某个绑定的值并解码成点位值。
pub(crate) fn decode_binding(
    binding: &PointBinding,
    offset: usize,
    values: &BlockValues,
) -> Result<PointValue> {
    if binding.kind.is_bit() {
        let BlockValues::Bits(bits) = values else {
            bail!("位区点位 {} 收到的是寄存器数据", binding.point_id);
        };
        let bit = *bits
            .get(offset)
            .with_context(|| format!("{} 位偏移 {offset} 越界", binding.point_id))?;
        if !matches!(binding.data_type, PointDataType::Boolean) {
            bail!("{} 是位区点位但目标类型不是 boolean", binding.point_id);
        }
        return Ok(PointValue::Boolean(bit));
    }

    let BlockValues::Words(words) = values else {
        bail!("寄存器点位 {} 收到的是位数据", binding.point_id);
    };

    let width = binding.raw.register_count() as usize;
    let slice = words.get(offset..offset + width).with_context(|| {
        format!(
            "{} 读取偏移 {offset} 宽度 {width} 越界（块内 {} 个寄存器）",
            binding.point_id,
            words.len()
        )
    })?;

    let numeric = match binding.raw {
        ModbusRawType::U16 => slice[0] as f64,
        ModbusRawType::I16 => (slice[0] as i16) as f64,
        ModbusRawType::U32 => combine_32(slice, binding.word_order) as f64,
        ModbusRawType::I32 => combine_32(slice, binding.word_order) as i32 as f64,
        ModbusRawType::F32 => f32::from_bits(combine_32(slice, binding.word_order)) as f64,
        ModbusRawType::Bool => bail!("{} 用 bool 编码却落在寄存器区", binding.point_id),
    };

    Ok(match binding.data_type {
        PointDataType::Double => PointValue::Double(numeric * binding.scale + binding.offset),
        PointDataType::Int32 => {
            let scaled = numeric * binding.scale + binding.offset;
            PointValue::Int32(scaled.round() as i32)
        }
        other => bail!(
            "{} 的采集目标类型 {:?} 不受支持（仅 double / int32 / boolean）",
            binding.point_id,
            other
        ),
    })
}

/// 两个 16 位寄存器拼成一个 32 位值；`WordOrder` 决定谁在高位。
fn combine_32(words: &[u16], order: WordOrder) -> u32 {
    let (high, low) = match order {
        WordOrder::Big => (u32::from(words[0]), u32::from(words[1])),
        WordOrder::Little => (u32::from(words[1]), u32::from(words[0])),
    };
    (high << 16) | (low & 0xffff)
}

#[cfg(test)]
mod tests {
    use super::{BlockValues, combine_32, decode_binding};
    use crate::codec::RegisterKind;
    use crate::config::PointBinding;
    use comm_config::{ModbusRawType, PointDataType, WordOrder};
    use comm_core::PointValue;

    fn binding(raw: ModbusRawType, data_type: PointDataType, order: WordOrder) -> PointBinding {
        PointBinding {
            point_id: "T".into(),
            unit_id: 1,
            kind: RegisterKind::Holding,
            address: 10,
            raw,
            word_order: order,
            scale: 1.0,
            offset: 0.0,
            data_type,
        }
    }

    #[test]
    fn decode_u16_i16_and_float() {
        let values = BlockValues::Words(vec![0x0064, 0xFFFE, 0x4248, 0x0000]);

        // u16 @0 = 100
        let b = binding(ModbusRawType::U16, PointDataType::Double, WordOrder::Big);
        assert_eq!(
            decode_binding(&b, 0, &values).unwrap(),
            PointValue::Double(100.0)
        );

        // i16 @1 = 0xFFFE = -2
        let b = binding(ModbusRawType::I16, PointDataType::Int32, WordOrder::Big);
        assert_eq!(
            decode_binding(&b, 1, &values).unwrap(),
            PointValue::Int32(-2)
        );

        // f32 @2 = 0x42480000 = 50.0（大端，高字在前）
        let b = binding(ModbusRawType::F32, PointDataType::Double, WordOrder::Big);
        assert_eq!(
            decode_binding(&b, 2, &values).unwrap(),
            PointValue::Double(50.0)
        );
    }

    #[test]
    fn word_order_flips_32bit_layout() {
        assert_eq!(combine_32(&[0x1234, 0x5678], WordOrder::Big), 0x1234_5678);
        assert_eq!(
            combine_32(&[0x1234, 0x5678], WordOrder::Little),
            0x5678_1234
        );

        // 同一个 f32 值，低字在前时要换一种排布才能读出同一个数。
        let big = binding(ModbusRawType::F32, PointDataType::Double, WordOrder::Big);
        let little = binding(ModbusRawType::F32, PointDataType::Double, WordOrder::Little);
        assert_eq!(
            decode_binding(&big, 0, &BlockValues::Words(vec![0x4248, 0x0000])).unwrap(),
            PointValue::Double(50.0)
        );
        assert_eq!(
            decode_binding(&little, 0, &BlockValues::Words(vec![0x0000, 0x4248])).unwrap(),
            PointValue::Double(50.0)
        );
    }

    #[test]
    fn scale_and_offset_apply_to_double() {
        let mut b = binding(ModbusRawType::U16, PointDataType::Double, WordOrder::Big);
        b.scale = 0.1;
        b.offset = -5.0;
        // 原始 1500 → 150 - 5 = 145
        assert_eq!(
            decode_binding(&b, 0, &BlockValues::Words(vec![1500])).unwrap(),
            PointValue::Double(145.0)
        );
    }

    #[test]
    fn bits_and_mismatch() {
        let mut b = binding(ModbusRawType::Bool, PointDataType::Boolean, WordOrder::Big);
        b.kind = RegisterKind::Coil;
        assert_eq!(
            decode_binding(&b, 2, &BlockValues::Bits(vec![false, true, true])).unwrap(),
            PointValue::Boolean(true)
        );

        // 位区点位拿到的是寄存器数据 → 报错而不是猜。
        assert!(decode_binding(&b, 0, &BlockValues::Words(vec![1])).is_err());

        // 越界也要报错。
        let word = binding(ModbusRawType::U16, PointDataType::Double, WordOrder::Big);
        assert!(decode_binding(&word, 5, &BlockValues::Words(vec![1, 2, 3])).is_err());
    }
}
