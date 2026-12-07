//! 同步 Modbus TCP 客户端。
//!
//! 采集端的运行模型是「一条阻塞线程按周期轮询」，所以这里用 `std::net::TcpStream`
//! 而不是 async 客户端：省掉在同步上下文里搭 runtime 的桥接，超时也由 socket
//! 的 `read_timeout` 直接兜住。
//!
//! 连接失败/超时后会**主动断开**（`stream = None`），下一次请求重新建连——PLC
//! 重启、交换机抖动都表现为同一类现象，采集中断一次不应该让进程退出。

use crate::codec::{self, ReadResult, RegisterKind};
use anyhow::{Context, Result, bail};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    time::Duration,
};

pub struct ModbusClient {
    endpoint: String,
    timeout: Duration,
    stream: Option<TcpStream>,
    transaction: u16,
}

impl ModbusClient {
    pub fn new(endpoint: impl Into<String>, timeout: Duration) -> Self {
        Self {
            endpoint: endpoint.into(),
            timeout,
            stream: None,
            transaction: 0,
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    /// 取下一条请求的事务号。必须写回，否则整条连接永远发事务号 1，
    /// 网关/重放防护会丢弃重复事务，抓包也无法把请求与响应配对。
    fn next_transaction(&mut self) -> u16 {
        self.transaction = self.transaction.wrapping_add(1);
        self.transaction
    }

    fn ensure_connected(&mut self) -> Result<&mut TcpStream> {
        if self.stream.is_none() {
            let addresses: Vec<SocketAddr> = self
                .endpoint
                .to_socket_addrs()
                .with_context(|| format!("解析 Modbus 地址失败: {}", self.endpoint))?
                .collect();
            let mut last_error = None;
            for address in addresses {
                match TcpStream::connect_timeout(&address, self.timeout) {
                    Ok(stream) => {
                        stream.set_read_timeout(Some(self.timeout))?;
                        stream.set_write_timeout(Some(self.timeout))?;
                        // 采集链路对延迟敏感，禁用 Nagle 避免小包拼包延迟。
                        let _ = stream.set_nodelay(true);
                        self.stream = Some(stream);
                        break;
                    }
                    Err(error) => last_error = Some(error),
                }
            }
            if self.stream.is_none() {
                let detail = last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "没有可用的解析地址".into());
                bail!("连接 Modbus 从站失败（{}）: {detail}", self.endpoint);
            }
        }
        Ok(self.stream.as_mut().expect("刚确认连接存在"))
    }

    pub fn read(
        &mut self,
        unit_id: u8,
        kind: RegisterKind,
        address: u16,
        count: u16,
    ) -> Result<ReadResult> {
        let limit = if kind.is_bit() {
            codec::MAX_READ_BITS
        } else {
            codec::MAX_READ_REGISTERS
        };
        if count == 0 || count > limit {
            bail!("读数量必须在 1..={limit}（现为 {count}）");
        }

        let transaction = self.next_transaction();
        let frame = codec::encode_read(transaction, unit_id, kind, address, count);
        let response = self
            .send_frame(unit_id, frame)
            .with_context(|| format!("读 {} @{address} 数量 {count} 失败", kind.as_str()))?;
        codec::decode_read(transaction, kind, count, &response)
    }

    pub fn write_single_register(&mut self, unit_id: u8, address: u16, value: u16) -> Result<()> {
        let transaction = self.next_transaction();
        let frame = codec::encode_write_single_register(transaction, unit_id, address, value);
        let response = self
            .send_frame(unit_id, frame)
            .with_context(|| format!("写寄存器 @{address} 失败"))?;
        codec::decode_write(transaction, codec::FC_WRITE_SINGLE_REGISTER, &response)
    }

    pub fn write_multiple_registers(
        &mut self,
        unit_id: u8,
        address: u16,
        values: &[u16],
    ) -> Result<()> {
        if values.is_empty() || values.len() as u16 > codec::MAX_WRITE_REGISTERS {
            bail!(
                "写数量必须在 1..={}（现为 {}）",
                codec::MAX_WRITE_REGISTERS,
                values.len()
            );
        }
        let transaction = self.next_transaction();
        let frame = codec::encode_write_multiple_registers(transaction, unit_id, address, values);
        let response = self
            .send_frame(unit_id, frame)
            .with_context(|| format!("写寄存器 @{address} 数量 {} 失败", values.len()))?;
        codec::decode_write(transaction, codec::FC_WRITE_MULTIPLE_REGISTERS, &response)
    }

    pub fn write_single_coil(&mut self, unit_id: u8, address: u16, value: bool) -> Result<()> {
        let transaction = self.next_transaction();
        let frame = codec::encode_write_single_coil(transaction, unit_id, address, value);
        let response = self
            .send_frame(unit_id, frame)
            .with_context(|| format!("写线圈 @{address} 失败"))?;
        codec::decode_write(transaction, codec::FC_WRITE_SINGLE_COIL, &response)
    }

    pub fn write_multiple_coils(
        &mut self,
        unit_id: u8,
        address: u16,
        values: &[bool],
    ) -> Result<()> {
        if values.is_empty() || values.len() as u16 > codec::MAX_WRITE_BITS {
            bail!(
                "写线圈数量必须在 1..={}（现为 {}）",
                codec::MAX_WRITE_BITS,
                values.len()
            );
        }
        let transaction = self.next_transaction();
        let frame = codec::encode_write_multiple_coils(transaction, unit_id, address, values);
        let response = self
            .send_frame(unit_id, frame)
            .with_context(|| format!("写线圈 @{address} 数量 {} 失败", values.len()))?;
        codec::decode_write(transaction, codec::FC_WRITE_MULTIPLE_COILS, &response)
    }

    fn send_frame(&mut self, unit_id: u8, frame: Vec<u8>) -> Result<Vec<u8>> {
        let result = (|| -> Result<Vec<u8>> {
            let stream = self.ensure_connected()?;
            stream
                .write_all(&frame)
                .with_context(|| format!("发送 Modbus 请求失败（unit {unit_id}）"))?;

            let mut header = [0u8; 6];
            stream
                .read_exact(&mut header)
                .context("读取 Modbus 响应头失败（可能超时或断链）")?;
            let length = u16::from_be_bytes([header[4], header[5]]) as usize;
            if !(1..=260).contains(&length) {
                bail!("Modbus 响应长度字段异常: {length}");
            }
            let mut rest = vec![0u8; length];
            stream
                .read_exact(&mut rest)
                .context("读取 Modbus 响应体失败")?;

            let mut response = Vec::with_capacity(6 + length);
            response.extend_from_slice(&header);
            response.extend_from_slice(&rest);
            Ok(response)
        })();

        if result.is_err() {
            // 任何 IO/协议异常都断开，下次请求重新建连，避免复用半死连接。
            self.stream = None;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::ModbusClient;
    use std::time::Duration;

    #[test]
    fn transaction_id_advances_per_request() {
        let mut client = ModbusClient::new("127.0.0.1:502", Duration::from_millis(1));
        assert_eq!(client.next_transaction(), 1);
        assert_eq!(client.next_transaction(), 2);
        client.transaction = u16::MAX;
        assert_eq!(client.next_transaction(), 0, "事务号应按 u16 回绕");
    }
}
