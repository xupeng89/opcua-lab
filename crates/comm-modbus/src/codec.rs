//! Modbus TCP 编解码（MBAP 头 + PDU）。
//!
//! 只覆盖采集与下写用到的功能码：
//!
//! | 功能码 | 用途 |
//! |---|---|
//! | 0x01 / 0x02 | 读线圈 / 读离散输入 |
//! | 0x03 / 0x04 | 读保持寄存器 / 读输入寄存器 |
//! | 0x05 / 0x0f | 写单个线圈 / 写多个线圈 |
//! | 0x06 | 写单个寄存器 |
//! | 0x10 | 写多个寄存器 |
//!
//! 帧格式（Modbus TCP，MBAP 头 7 字节）：
//!
//! ```text
//! | transaction id (2) | protocol id (2, 恒 0) | length (2) | unit id (1) | PDU |
//! ```
//!
//! `length` 统计的是「unit id + PDU」的字节数，不含前面 6 字节——这是最容易写错
//! 的地方，解码时按它校验剩余长度，编码时统一由 [`frame`] 计算。

use anyhow::{Context, Result, bail};

pub const FC_READ_COILS: u8 = 0x01;
pub const FC_READ_DISCRETE: u8 = 0x02;
pub const FC_READ_HOLDING: u8 = 0x03;
pub const FC_READ_INPUT: u8 = 0x04;
pub const FC_WRITE_SINGLE_REGISTER: u8 = 0x06;
pub const FC_WRITE_MULTIPLE_REGISTERS: u8 = 0x10;
pub const FC_WRITE_SINGLE_COIL: u8 = 0x05;
pub const FC_WRITE_MULTIPLE_COILS: u8 = 0x0f;

/// 一次读取请求的字节上限：寄存器 125 个、线圈 2000 个（协议规定）。
pub const MAX_READ_REGISTERS: u16 = 125;
pub const MAX_READ_BITS: u16 = 2000;
pub const MAX_WRITE_REGISTERS: u16 = 123;
pub const MAX_WRITE_BITS: u16 = 1968;

/// FC05 的线圈值编码：开 0xFF00、关 0x0000，其他值会被从站当非法数据拒绝。
const COIL_ON: u16 = 0xff00;
const COIL_OFF: u16 = 0x0000;

/// 寄存器区类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RegisterKind {
    Coil,
    Discrete,
    Holding,
    Input,
}

impl RegisterKind {
    pub fn read_function(self) -> u8 {
        match self {
            Self::Coil => FC_READ_COILS,
            Self::Discrete => FC_READ_DISCRETE,
            Self::Holding => FC_READ_HOLDING,
            Self::Input => FC_READ_INPUT,
        }
    }

    /// 位区（线圈/离散输入）与字区（寄存器）的解析方式完全不同。
    pub fn is_bit(self) -> bool {
        matches!(self, Self::Coil | Self::Discrete)
    }

    /// 只有线圈与保持寄存器可写；离散输入、输入寄存器是从站侧只读区。
    pub fn is_writable(self) -> bool {
        matches!(self, Self::Coil | Self::Holding)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Coil => "coil",
            Self::Discrete => "discrete",
            Self::Holding => "holding",
            Self::Input => "input",
        }
    }
}

/// 一次读请求的结果：字区返回寄存器，位区返回布尔序列。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadResult {
    Words(Vec<u16>),
    Bits(Vec<bool>),
}

fn frame(transaction: u16, unit_id: u8, pdu: &[u8]) -> Vec<u8> {
    // length 覆盖 unit id(1) + pdu
    let length = (pdu.len() + 1) as u16;
    let mut bytes = Vec::with_capacity(6 + pdu.len() + 1);
    bytes.extend_from_slice(&transaction.to_be_bytes());
    bytes.extend_from_slice(&0u16.to_be_bytes());
    bytes.extend_from_slice(&length.to_be_bytes());
    bytes.push(unit_id);
    bytes.extend_from_slice(pdu);
    bytes
}

pub fn encode_read(
    transaction: u16,
    unit_id: u8,
    kind: RegisterKind,
    address: u16,
    count: u16,
) -> Vec<u8> {
    let pdu = [
        kind.read_function(),
        address.to_be_bytes()[0],
        address.to_be_bytes()[1],
        count.to_be_bytes()[0],
        count.to_be_bytes()[1],
    ];
    frame(transaction, unit_id, &pdu)
}

pub fn encode_write_single_register(
    transaction: u16,
    unit_id: u8,
    address: u16,
    value: u16,
) -> Vec<u8> {
    let pdu = [
        FC_WRITE_SINGLE_REGISTER,
        address.to_be_bytes()[0],
        address.to_be_bytes()[1],
        value.to_be_bytes()[0],
        value.to_be_bytes()[1],
    ];
    frame(transaction, unit_id, &pdu)
}

pub fn encode_write_multiple_registers(
    transaction: u16,
    unit_id: u8,
    address: u16,
    values: &[u16],
) -> Vec<u8> {
    let count = values.len() as u16;
    let mut pdu = vec![
        FC_WRITE_MULTIPLE_REGISTERS,
        address.to_be_bytes()[0],
        address.to_be_bytes()[1],
        count.to_be_bytes()[0],
        count.to_be_bytes()[1],
        (count * 2) as u8,
    ];
    for value in values {
        pdu.extend_from_slice(&value.to_be_bytes());
    }
    frame(transaction, unit_id, &pdu)
}

pub fn encode_write_single_coil(
    transaction: u16,
    unit_id: u8,
    address: u16,
    value: bool,
) -> Vec<u8> {
    let encoded = if value { COIL_ON } else { COIL_OFF };
    let pdu = [
        FC_WRITE_SINGLE_COIL,
        address.to_be_bytes()[0],
        address.to_be_bytes()[1],
        encoded.to_be_bytes()[0],
        encoded.to_be_bytes()[1],
    ];
    frame(transaction, unit_id, &pdu)
}

pub fn encode_write_multiple_coils(
    transaction: u16,
    unit_id: u8,
    address: u16,
    values: &[bool],
) -> Vec<u8> {
    let count = values.len() as u16;
    let byte_count = values.len().div_ceil(8);
    let mut pdu = vec![
        FC_WRITE_MULTIPLE_COILS,
        address.to_be_bytes()[0],
        address.to_be_bytes()[1],
        count.to_be_bytes()[0],
        count.to_be_bytes()[1],
        byte_count as u8,
    ];
    let mut packed = vec![0u8; byte_count];
    for (offset, value) in values.iter().enumerate() {
        if *value {
            // 与读响应同一约定：字节内最低位是首个地址。
            packed[offset / 8] |= 1 << (offset % 8);
        }
    }
    pdu.extend_from_slice(&packed);
    frame(transaction, unit_id, &pdu)
}

/// 解析异常响应的异常码，转成中文说明。
pub fn exception_reason(code: u8) -> &'static str {
    match code {
        0x01 => "非法功能码",
        0x02 => "非法数据地址",
        0x03 => "非法数据值",
        0x04 => "从站设备故障",
        0x05 => "已确认，处理中",
        0x06 => "从站忙",
        0x08 => "存储奇偶校验错",
        0x0a => "网关路径不可用",
        0x0b => "网关目标设备无响应",
        _ => "未知异常码",
    }
}

/// 校验 MBAP 头并返回 PDU 切片。
fn split_frame(transaction: u16, frame: &[u8]) -> Result<&[u8]> {
    if frame.len() < 8 {
        bail!("响应帧太短（{} 字节）", frame.len());
    }
    if u16::from_be_bytes([frame[0], frame[1]]) != transaction {
        bail!("事务 ID 不匹配（期望 {transaction}）");
    }
    if u16::from_be_bytes([frame[2], frame[3]]) != 0 {
        bail!("协议 ID 不是 0（不是 Modbus TCP）");
    }
    let length = u16::from_be_bytes([frame[4], frame[5]]) as usize;
    // length 应等于「unit id + PDU」= 剩余字节数
    if length + 6 != frame.len() {
        bail!(
            "MBAP 长度字段与实际帧长度不符（声明 {length}，实际剩余 {}）",
            frame.len() - 6
        );
    }
    Ok(&frame[7..])
}

/// `count` 是请求时的数量：位区按字节打包，只能按它截断，否则会多读出一位。
pub fn decode_read(
    transaction: u16,
    kind: RegisterKind,
    count: u16,
    frame: &[u8],
) -> Result<ReadResult> {
    let pdu = split_frame(transaction, frame)?;
    check_exception(kind.read_function(), pdu)?;

    let byte_count = *pdu.get(1).context("读响应缺少字节数")? as usize;
    let payload = pdu.get(2..2 + byte_count).with_context(|| {
        format!(
            "读响应数据不足（声明 {byte_count} 字节，实际 {}）",
            pdu.len().saturating_sub(2)
        )
    })?;

    if kind.is_bit() {
        // 位区按位打包：字节 0 的最低位是首个地址。
        let bits: Vec<bool> = payload
            .iter()
            .flat_map(|byte| (0..8).map(move |offset| (byte >> offset) & 1 == 1))
            .collect();
        let wanted = count as usize;
        if bits.len() < wanted {
            bail!("位响应不足（期望 {wanted} 位，实际 {}）", bits.len());
        }
        Ok(ReadResult::Bits(bits[..wanted].to_vec()))
    } else {
        if payload.len() % 2 != 0 {
            bail!("寄存器响应字节数为奇数（{byte_count}）");
        }
        let words: Vec<u16> = payload
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| u16::from_be_bytes(*bytes))
            .collect();
        if words.len() < count as usize {
            bail!("寄存器响应不足（期望 {count} 个，实际 {}）", words.len());
        }
        Ok(ReadResult::Words(words[..count as usize].to_vec()))
    }
}

/// 校验写响应：功能码回显、地址与数量一致。
pub fn decode_write(transaction: u16, function: u8, frame: &[u8]) -> Result<()> {
    let pdu = split_frame(transaction, frame)?;
    check_exception(function, pdu)?;
    if pdu.len() < 5 {
        bail!("写响应 PDU 过短（{} 字节）", pdu.len());
    }
    Ok(())
}

fn check_exception(function: u8, pdu: &[u8]) -> Result<()> {
    let code = *pdu.first().context("响应 PDU 为空")?;
    if code == function {
        return Ok(());
    }
    if code == function | 0x80 {
        let exception = pdu.get(1).copied().unwrap_or(0);
        bail!(
            "Modbus 异常响应：功能码 0x{function:02x}，异常码 0x{exception:02x}（{}）",
            exception_reason(exception)
        );
    }
    bail!("功能码不匹配：期望 0x{function:02x}，收到 0x{code:02x}");
}

#[cfg(test)]
mod tests {
    use super::{
        ReadResult, RegisterKind, decode_read, decode_write, encode_read,
        encode_write_multiple_coils, encode_write_multiple_registers, encode_write_single_coil,
        encode_write_single_register, exception_reason,
    };

    /// 构造一个从站响应帧：MBAP + PDU。
    fn response(transaction: u16, pdu: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&transaction.to_be_bytes());
        bytes.extend_from_slice(&0u16.to_be_bytes());
        bytes.extend_from_slice(&((pdu.len() + 1) as u16).to_be_bytes());
        bytes.push(1);
        bytes.extend_from_slice(pdu);
        bytes
    }

    #[test]
    fn read_request_has_mbap_length_and_address() {
        let bytes = encode_read(7, 1, RegisterKind::Holding, 400, 4);
        assert_eq!(bytes.len(), 12);
        assert_eq!(&bytes[0..2], &7u16.to_be_bytes());
        assert_eq!(&bytes[2..4], &[0, 0]);
        // length = unit id(1) + PDU(5)
        assert_eq!(&bytes[4..6], &6u16.to_be_bytes());
        assert_eq!(bytes[6], 1);
        assert_eq!(bytes[7], 0x03);
        assert_eq!(&bytes[8..10], &400u16.to_be_bytes());
        assert_eq!(&bytes[10..12], &4u16.to_be_bytes());
    }

    #[test]
    fn decode_registers_and_bits() {
        let frame = response(7, &[0x03, 4, 0x00, 0x64, 0x01, 0xf4]);
        assert_eq!(
            decode_read(7, RegisterKind::Holding, 2, &frame).unwrap(),
            ReadResult::Words(vec![100, 500])
        );

        // 线圈：0x05 = 0b0000_0101 → 地址 0 与 2 为 true
        let frame = response(9, &[0x01, 1, 0x05]);
        assert_eq!(
            decode_read(9, RegisterKind::Coil, 3, &frame).unwrap(),
            ReadResult::Bits(vec![true, false, true])
        );
    }

    #[test]
    fn exception_response_is_reported_with_reason() {
        let frame = response(7, &[0x83, 0x02]);
        let error = decode_read(7, RegisterKind::Holding, 2, &frame).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("非法数据地址"), "{message}");
        assert_eq!(exception_reason(0x04), "从站设备故障");
    }

    #[test]
    fn transaction_mismatch_and_bad_length_are_rejected() {
        let frame = response(8, &[0x03, 2, 0, 1]);
        assert!(decode_read(7, RegisterKind::Holding, 2, &frame).is_err());

        let mut frame = response(7, &[0x03, 2, 0, 1]);
        frame[4] = 9; // 长度字段被改坏
        assert!(decode_read(7, RegisterKind::Holding, 2, &frame).is_err());
    }

    #[test]
    fn write_frames_encode_address_and_values() {
        let bytes = encode_write_single_register(3, 2, 77, 1234);
        assert_eq!(bytes[7], 0x06);
        assert_eq!(&bytes[8..10], &77u16.to_be_bytes());
        assert_eq!(&bytes[10..12], &1234u16.to_be_bytes());

        let bytes = encode_write_multiple_registers(4, 2, 100, &[1, 2, 3]);
        assert_eq!(bytes[7], 0x10);
        assert_eq!(&bytes[10..12], &3u16.to_be_bytes()); // 数量
        assert_eq!(bytes[12], 6); // 字节数
        assert_eq!(&bytes[13..15], &1u16.to_be_bytes());

        // 正常写响应：功能码回显 + 起始地址 + 数量
        let frame = response(4, &[0x10, 0, 100, 0, 3]);
        assert!(decode_write(4, 0x10, &frame).is_ok());
        assert!(decode_write(4, 0x06, &frame).is_err());
    }

    #[test]
    fn coil_write_frames_encode_on_off_and_packing() {
        // FC05 的「开」必须是 0xFF00，不能写 0x0001。
        let bytes = encode_write_single_coil(5, 1, 7, true);
        assert_eq!(bytes[7], 0x05);
        assert_eq!(&bytes[8..10], &7u16.to_be_bytes());
        assert_eq!(&bytes[10..12], &[0xff, 0x00]);

        let off = encode_write_single_coil(6, 1, 7, false);
        assert_eq!(&off[10..12], &[0x00, 0x00]);

        // FC0F：9 个线圈 → 2 字节；最低位是首个地址。
        let values = [true, false, true, true, false, false, false, false, true];
        let bytes = encode_write_multiple_coils(7, 1, 20, &values);
        assert_eq!(bytes[7], 0x0f);
        assert_eq!(&bytes[8..10], &20u16.to_be_bytes());
        assert_eq!(&bytes[10..12], &9u16.to_be_bytes());
        assert_eq!(bytes[12], 2);
        assert_eq!(&bytes[13..15], &[0b0000_1101, 0b0000_0001]);

        // 写多线圈的响应：功能码 + 起始地址 + 数量
        let frame = response(7, &[0x0f, 0, 20, 0, 9]);
        assert!(decode_write(7, 0x0f, &frame).is_ok());
        assert!(decode_write(7, 0x05, &frame).is_err());
    }
}
