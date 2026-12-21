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
use comm_core::source::{
    PointUpdateSink, PointValueSource, PointValueUpdate, SourceRuntimeContext,
};
use comm_core::{PointQuality, PointValue, PointWriteRequest};
use comm_points::{ModbusRawType, PointDataType, WordOrder};
use std::{collections::HashMap, thread, time::Duration};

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
        // 点位 → 绑定：UA 写入只带 point_id，这里按 id 找寄存器地址与编码方式。
        let mut bindings: HashMap<String, PointBinding> = HashMap::new();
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
                        bindings = next
                            .blocks
                            .iter()
                            .flat_map(|block| block.bindings.iter())
                            .map(|binding| (binding.point_id.clone(), binding.clone()))
                            .collect();
                        plan = next;
                        plan_generation = Some(generation);
                    }
                    Err(error) => {
                        comm_core::log_err!("[{}] 采集计划构建失败: {error:#}", self.name);
                        plan = ModbusPlan::default();
                        bindings.clear();
                        plan_generation = Some(generation);
                    }
                }
            }

            if plan.blocks.is_empty() {
                thread::sleep(self.poll_interval);
                continue;
            }

            // 先下发回写、再读：同轮读到的是 PLC 接受后的值，写入失败则保留旧值。
            apply_writes(&mut client, context, &bindings, &self.name);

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

/// 把 UA 侧已落库的写入下发到从站。
///
/// coil 用 FC05，连续地址的多条线圈写合并成 FC15；holding 用 FC06/FC16。
/// discrete/input 是从站侧只读区，遇到记一条错误并丢弃，不静默改写别的点位。
fn apply_writes(
    client: &mut ModbusClient,
    context: &SourceRuntimeContext,
    bindings: &HashMap<String, PointBinding>,
    source_name: &str,
) {
    let Some(queue) = context.write_back() else {
        return;
    };

    let requests = queue.drain();
    let mut index = 0;
    while index < requests.len() {
        if context.is_shutdown() {
            return;
        }
        let request = &requests[index];
        let Some(binding) = bindings.get(&request.point_id) else {
            comm_core::log_err!(
                "[{source_name}] 回写失败: 点位 {} 没有 Modbus 绑定",
                request.point_id
            );
            index += 1;
            continue;
        };
        if !binding.kind.is_writable() {
            comm_core::log_err!(
                "[{source_name}] 回写失败: {} 位于 {} 区，只有 coil / holding 可写",
                binding.point_id,
                binding.kind.as_str()
            );
            index += 1;
            continue;
        }

        if binding.kind == crate::codec::RegisterKind::Holding {
            // 同一个从站地址可能被多个点位映射；写入按绑定地址走，读回由下一轮采集校验。
            let words = match encode_binding(binding, &request.value) {
                Ok(words) => words,
                Err(error) => {
                    comm_core::log_err!(
                        "[{source_name}] 回写编码失败 {}: {error:#}",
                        binding.point_id
                    );
                    index += 1;
                    continue;
                }
            };
            let result = if words.len() == 1 {
                client.write_single_register(binding.unit_id, binding.address, words[0])
            } else {
                client.write_multiple_registers(binding.unit_id, binding.address, &words)
            };
            match result {
                Ok(()) => comm_core::log_out!(
                    "[{source_name}] 回写 {} = {:?} → {} 地址 {}（{} 个字）",
                    binding.point_id,
                    request.value,
                    binding.kind.as_str(),
                    binding.address,
                    words.len()
                ),
                Err(error) => {
                    comm_core::log_err!("[{source_name}] 回写 {} 失败: {error:#}", binding.point_id)
                }
            }
            index += 1;
            continue;
        }

        // 线圈区：先编码首条，再看后面是否有同从站、地址连续的线圈写。
        let first = match encode_coil(binding, &request.value) {
            Ok(value) => value,
            Err(error) => {
                comm_core::log_err!(
                    "[{source_name}] 回写编码失败 {}: {error:#}",
                    binding.point_id
                );
                index += 1;
                continue;
            }
        };
        let (values, next) = coil_run(&requests, bindings, index, first);
        // 首条编码失败时不进入这里；合并后仍可能只有 1 条，退回 FC05。
        let single = values.len() == 1;
        let result = if single {
            client.write_single_coil(binding.unit_id, binding.address, values[0])
        } else {
            client.write_multiple_coils(binding.unit_id, binding.address, &values)
        };
        match result {
            Ok(()) => {
                for (offset, written) in requests[index..next].iter().enumerate() {
                    comm_core::log_out!(
                        "[{source_name}] 回写 {} = {:?} → coil 地址 {}（{}）",
                        written.point_id,
                        written.value,
                        binding.address + offset as u16,
                        if single { "FC05" } else { "FC15" }
                    );
                }
            }
            Err(error) => {
                for written in &requests[index..next] {
                    comm_core::log_err!(
                        "[{source_name}] 回写 {} 失败: {error:#}",
                        written.point_id
                    );
                }
            }
        }
        index = next;
    }
}

/// 从 `start` 起把同从站、地址连续且可编码的线圈写收成一组。
///
/// 返回（位值, 结束下标）。遇到地址不连续、跨从站或编码失败就停在该条之前，
/// 由外层循环按单条处理并记录具体错误——这里不吞掉后一条。
fn coil_run(
    requests: &[PointWriteRequest],
    bindings: &HashMap<String, PointBinding>,
    start: usize,
    first: bool,
) -> (Vec<bool>, usize) {
    let binding = &bindings[&requests[start].point_id];
    let mut values = vec![first];
    let mut next = start + 1;
    while next < requests.len() {
        let candidate = &requests[next];
        let Some(candidate_binding) = bindings.get(&candidate.point_id) else {
            break;
        };
        let consecutive = candidate_binding.kind == crate::codec::RegisterKind::Coil
            && candidate_binding.unit_id == binding.unit_id
            && u32::from(candidate_binding.address)
                == u32::from(binding.address) + values.len() as u32;
        if !consecutive || values.len() as u16 >= crate::codec::MAX_WRITE_BITS {
            break;
        }
        let Ok(value) = encode_coil(candidate_binding, &candidate.value) else {
            break;
        };
        values.push(value);
        next += 1;
    }
    (values, next)
}

/// 工程值 → 寄存器原始字（`decode_binding` 的逆变换）。
fn encode_binding(binding: &PointBinding, value: &PointValue) -> Result<Vec<u16>> {
    let numeric = match (binding.data_type, value) {
        (PointDataType::Double, PointValue::Double(value)) => *value,
        (PointDataType::Int32 | PointDataType::Enum, PointValue::Int32(value)) => f64::from(*value),
        // 现场偶有「double 点位配 int32 编码」的混用，跨类型只做一次宽化，不拒绝。
        (PointDataType::Double, PointValue::Int32(value)) => f64::from(*value),
        (PointDataType::Int32 | PointDataType::Enum, PointValue::Double(value)) => *value,
        _ => bail!(
            "{} 的写入类型 {:?} 与点位类型 {:?} 不匹配",
            binding.point_id,
            value,
            binding.data_type
        ),
    };
    if binding.scale == 0.0 {
        bail!("{} 的 scale 为 0，无法反算原始值", binding.point_id);
    }

    let raw = (numeric - binding.offset) / binding.scale;
    let words = match binding.raw {
        ModbusRawType::U16 => vec![raw.round() as u16],
        ModbusRawType::I16 => vec![(raw.round() as i16) as u16],
        ModbusRawType::U32 => split_32(raw.round() as u32, binding.word_order),
        ModbusRawType::I32 => split_32((raw.round() as i32) as u32, binding.word_order),
        ModbusRawType::F32 => split_32((raw as f32).to_bits(), binding.word_order),
        ModbusRawType::Bool => bail!("{} 用 bool 编码却落在寄存器区", binding.point_id),
    };
    Ok(words)
}

/// 线圈点位只接受布尔写入；数值点位写线圈容易把「0.0/1.0」误当开关，直接拒绝。
fn encode_coil(binding: &PointBinding, value: &PointValue) -> Result<bool> {
    match (binding.data_type, value) {
        (PointDataType::Boolean, PointValue::Boolean(flag)) => Ok(*flag),
        _ => bail!(
            "{} 的写入类型 {:?} 与线圈点位类型 {:?} 不匹配",
            binding.point_id,
            value,
            binding.data_type
        ),
    }
}

/// 32 位值拆成两个寄存器，顺序与 `combine_32` 相反。
fn split_32(value: u32, order: WordOrder) -> Vec<u16> {
    let high = (value >> 16) as u16;
    let low = value as u16;
    match order {
        WordOrder::Big => vec![high, low],
        WordOrder::Little => vec![low, high],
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
        PointDataType::Int32 | PointDataType::Enum => {
            let scaled = numeric * binding.scale + binding.offset;
            PointValue::Int32(scaled.round() as i32)
        }
        other => bail!(
            "{} 的采集目标类型 {:?} 不受支持（仅 double / int32 / enum / boolean）",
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
    use super::{BlockValues, coil_run, combine_32, decode_binding, encode_binding, split_32};
    use crate::codec::RegisterKind;
    use crate::config::PointBinding;
    use comm_core::{PointValue, PointWriteRequest};
    use comm_points::{ModbusRawType, PointDataType, WordOrder};
    use std::collections::HashMap;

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

    fn coil_binding(id: &str, address: u16) -> PointBinding {
        PointBinding {
            point_id: id.into(),
            unit_id: 1,
            kind: RegisterKind::Coil,
            address,
            raw: ModbusRawType::Bool,
            word_order: WordOrder::Big,
            scale: 1.0,
            offset: 0.0,
            data_type: PointDataType::Boolean,
        }
    }

    fn write(id: &str, value: bool) -> PointWriteRequest {
        PointWriteRequest {
            point_id: id.into(),
            value: PointValue::Boolean(value),
        }
    }

    #[test]
    fn coil_run_stops_at_gaps_and_type_errors() {
        let mut bindings = HashMap::new();
        for (id, address) in [("A", 10), ("B", 11), ("C", 13)] {
            bindings.insert(id.to_string(), coil_binding(id, address));
        }
        let requests = vec![write("A", true), write("B", false), write("C", true)];

        let (values, end) = coil_run(&requests, &bindings, 0, true);
        assert_eq!(values, vec![true, false], "A/B 连续，合并成一次 FC15");
        assert_eq!(end, 2, "C 与 B 不连续，留给下一条单写");

        // 后续条目类型不对时不并入，也不吞掉，交回外层逐条报错。
        bindings.get_mut("B").unwrap().data_type = PointDataType::Int32;
        let (values, end) = coil_run(&requests, &bindings, 0, true);
        assert_eq!(values, vec![true]);
        assert_eq!(end, 1);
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
    fn encode_is_inverse_of_decode() {
        // 同一份绑定：工程值 → 原始字 → 解码回来必须还是原值。
        let mut scaled = binding(ModbusRawType::F32, PointDataType::Double, WordOrder::Little);
        scaled.scale = 0.5;
        scaled.offset = 10.0;
        let words = encode_binding(&scaled, &PointValue::Double(35.0)).unwrap();
        assert_eq!(
            decode_binding(&scaled, 0, &BlockValues::Words(words)).unwrap(),
            PointValue::Double(35.0)
        );

        let i32 = binding(ModbusRawType::I32, PointDataType::Int32, WordOrder::Big);
        let words = encode_binding(&i32, &PointValue::Int32(-70_000)).unwrap();
        assert_eq!(
            decode_binding(&i32, 0, &BlockValues::Words(words)).unwrap(),
            PointValue::Int32(-70_000)
        );

        let u16 = binding(ModbusRawType::U16, PointDataType::Double, WordOrder::Big);
        assert_eq!(
            encode_binding(&u16, &PointValue::Double(42.4)).unwrap(),
            vec![42],
            "u16 按四舍五入落寄存器"
        );
    }

    #[test]
    fn enum_binding_round_trips_as_int32() {
        let mode = binding(ModbusRawType::I32, PointDataType::Enum, WordOrder::Big);
        let words = encode_binding(&mode, &PointValue::Int32(7)).unwrap();
        assert_eq!(
            decode_binding(&mode, 0, &BlockValues::Words(words)).unwrap(),
            PointValue::Int32(7)
        );
        // 兼容现场把枚举当普通数值写回的场景：int32 绑定与枚举绑定互相可写。
        assert_eq!(
            encode_binding(&mode, &PointValue::Double(2.0)).unwrap(),
            vec![0, 2]
        );
    }

    #[test]
    fn encode_rejects_mismatch_and_zero_scale() {
        let mut b = binding(ModbusRawType::U16, PointDataType::Double, WordOrder::Big);
        assert!(encode_binding(&b, &PointValue::String("x".into())).is_err());

        b.scale = 0.0;
        assert!(encode_binding(&b, &PointValue::Double(1.0)).is_err());

        assert_eq!(split_32(0x1234_5678, WordOrder::Big), vec![0x1234, 0x5678]);
        assert_eq!(
            split_32(0x1234_5678, WordOrder::Little),
            vec![0x5678, 0x1234]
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
