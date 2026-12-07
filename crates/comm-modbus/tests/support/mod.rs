//! 测试用假 Modbus 从站：内存寄存器 + 可注入异常码。
//!
//! 只实现采集端会用到的功能码（0x01/0x02/0x03/0x04/0x06/0x10）；
//! 目的是验证「真报文往返」，不是模拟一台完整 PLC。

use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

pub struct FakeSlave {
    pub addr: SocketAddr,
    registers: Arc<Mutex<HashMap<u16, u16>>>,
    bits: Arc<Mutex<HashMap<u16, bool>>>,
    functions: Arc<Mutex<Vec<u8>>>,
    exception: Arc<Mutex<Option<u8>>>,
    stop: Arc<AtomicBool>,
}

impl FakeSlave {
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn set_register(&self, address: u16, value: u16) {
        self.registers.lock().unwrap().insert(address, value);
    }

    pub fn register(&self, address: u16) -> Option<u16> {
        self.registers.lock().unwrap().get(&address).copied()
    }

    pub fn set_bit(&self, address: u16, value: bool) {
        self.bits.lock().unwrap().insert(address, value);
    }

    pub fn bit(&self, address: u16) -> bool {
        self.bits
            .lock()
            .unwrap()
            .get(&address)
            .copied()
            .unwrap_or(false)
    }

    /// 从站收到过的功能码序列，用来断言回写到底走了 FC05 还是 FC15。
    pub fn functions(&self) -> Vec<u8> {
        self.functions.lock().unwrap().clone()
    }

    /// 让从站对**下一个及之后的所有请求**返回异常码；传 `None` 恢复正常。
    pub fn set_exception(&self, code: Option<u8>) {
        *self.exception.lock().unwrap() = code;
    }

    /// 停掉从站（用于验证采集端断链降级）。
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        // 主动连一次唤醒阻塞在 accept 的线程。
        let _ = TcpStream::connect(self.addr);
    }
}

pub fn spawn_fake_slave() -> FakeSlave {
    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定假从站端口");
    let addr = listener.local_addr().unwrap();
    let registers = Arc::new(Mutex::new(HashMap::new()));
    let bits = Arc::new(Mutex::new(HashMap::new()));
    let functions = Arc::new(Mutex::new(Vec::new()));
    let exception = Arc::new(Mutex::new(None));
    let stop = Arc::new(AtomicBool::new(false));

    let slave = FakeSlave {
        addr,
        registers: Arc::clone(&registers),
        bits: Arc::clone(&bits),
        functions: Arc::clone(&functions),
        exception: Arc::clone(&exception),
        stop: Arc::clone(&stop),
    };

    let thread_stop = Arc::clone(&stop);
    thread::spawn(move || {
        for stream in listener.incoming() {
            if thread_stop.load(Ordering::Relaxed) {
                break;
            }
            let Ok(stream) = stream else { continue };
            let registers = Arc::clone(&registers);
            let bits = Arc::clone(&bits);
            let functions = Arc::clone(&functions);
            let exception = Arc::clone(&exception);
            let session_stop = Arc::clone(&thread_stop);
            thread::spawn(move || {
                serve(stream, registers, bits, functions, exception, session_stop)
            });
        }
    });

    slave
}

fn serve(
    mut stream: TcpStream,
    registers: Arc<Mutex<HashMap<u16, u16>>>,
    bits: Arc<Mutex<HashMap<u16, bool>>>,
    functions: Arc<Mutex<Vec<u8>>>,
    exception: Arc<Mutex<Option<u8>>>,
    stop: Arc<AtomicBool>,
) {
    // 短超时 + 每次循环查 stop：shutdown 后已建立的连接要尽快断开，
    // 否则采集端会一直读到「还在线的从站」，测不出断链降级。
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .ok();
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Some((transaction, unit_id, pdu)) = read_request(&mut stream) else {
            return;
        };
        functions.lock().unwrap().push(pdu[0]);

        if let Some(code) = *exception.lock().unwrap() {
            let function = pdu[0];
            write_response(&mut stream, transaction, unit_id, &[function | 0x80, code]);
            continue;
        }

        let function = pdu[0];
        let response = match function {
            0x01 | 0x02 => read_bits(&pdu, &bits),
            0x03 | 0x04 => read_registers(&pdu, &registers),
            0x06 => write_single_register(&pdu, &registers),
            0x10 => write_multiple_registers(&pdu, &registers),
            0x05 => write_single_coil(&pdu, &bits),
            0x0f => write_multiple_coils(&pdu, &bits),
            _ => vec![function | 0x80, 0x01],
        };
        write_response(&mut stream, transaction, unit_id, &response);
    }
}

fn read_request(stream: &mut TcpStream) -> Option<(u16, u8, Vec<u8>)> {
    let mut header = [0u8; 6];
    stream.read_exact(&mut header).ok()?;
    let transaction = u16::from_be_bytes([header[0], header[1]]);
    let length = u16::from_be_bytes([header[4], header[5]]) as usize;
    if length == 0 || length > 260 {
        return None;
    }
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).ok()?;
    let unit_id = body[0];
    Some((transaction, unit_id, body[1..].to_vec()))
}

fn write_response(stream: &mut TcpStream, transaction: u16, unit_id: u8, pdu: &[u8]) {
    let mut frame = Vec::with_capacity(7 + pdu.len());
    frame.extend_from_slice(&transaction.to_be_bytes());
    frame.extend_from_slice(&0u16.to_be_bytes());
    frame.extend_from_slice(&((pdu.len() + 1) as u16).to_be_bytes());
    frame.push(unit_id);
    frame.extend_from_slice(pdu);
    let _ = stream.write_all(&frame);
}

fn read_registers(pdu: &[u8], registers: &Arc<Mutex<HashMap<u16, u16>>>) -> Vec<u8> {
    let start = u16::from_be_bytes([pdu[1], pdu[2]]);
    let count = u16::from_be_bytes([pdu[3], pdu[4]]);
    if count == 0 || count > 125 {
        return vec![pdu[0] | 0x80, 0x03];
    }
    let map = registers.lock().unwrap();
    let mut response = vec![pdu[0], (count * 2) as u8];
    for offset in 0..count {
        let value = map.get(&(start + offset)).copied().unwrap_or(0);
        response.extend_from_slice(&value.to_be_bytes());
    }
    response
}

fn read_bits(pdu: &[u8], bits: &Arc<Mutex<HashMap<u16, bool>>>) -> Vec<u8> {
    let start = u16::from_be_bytes([pdu[1], pdu[2]]);
    let count = u16::from_be_bytes([pdu[3], pdu[4]]);
    if count == 0 || count > 2000 {
        return vec![pdu[0] | 0x80, 0x03];
    }
    let map = bits.lock().unwrap();
    let byte_count = count.div_ceil(8);
    let mut response = vec![pdu[0], byte_count as u8];
    let mut packed = vec![0u8; byte_count as usize];
    for offset in 0..count {
        if map.get(&(start + offset)).copied().unwrap_or(false) {
            packed[(offset / 8) as usize] |= 1 << (offset % 8);
        }
    }
    response.extend_from_slice(&packed);
    response
}

fn write_single_register(pdu: &[u8], registers: &Arc<Mutex<HashMap<u16, u16>>>) -> Vec<u8> {
    let address = u16::from_be_bytes([pdu[1], pdu[2]]);
    let value = u16::from_be_bytes([pdu[3], pdu[4]]);
    registers.lock().unwrap().insert(address, value);
    pdu.to_vec()
}

fn write_multiple_registers(pdu: &[u8], registers: &Arc<Mutex<HashMap<u16, u16>>>) -> Vec<u8> {
    let start = u16::from_be_bytes([pdu[1], pdu[2]]);
    let count = u16::from_be_bytes([pdu[3], pdu[4]]);
    let mut map = registers.lock().unwrap();
    for offset in 0..count {
        let base = 6 + (offset as usize) * 2;
        let value = u16::from_be_bytes([pdu[base], pdu[base + 1]]);
        map.insert(start + offset, value);
    }
    // 写多寄存器的响应：功能码 + 起始地址 + 数量
    vec![pdu[0], pdu[1], pdu[2], pdu[3], pdu[4]]
}

fn write_single_coil(pdu: &[u8], bits: &Arc<Mutex<HashMap<u16, bool>>>) -> Vec<u8> {
    let address = u16::from_be_bytes([pdu[1], pdu[2]]);
    let value = u16::from_be_bytes([pdu[3], pdu[4]]);
    match value {
        0xff00 => bits.lock().unwrap().insert(address, true),
        0x0000 => bits.lock().unwrap().insert(address, false),
        // 协议只接受这两个值；其他值按「非法数据值」回异常。
        _ => return vec![pdu[0] | 0x80, 0x03],
    };
    pdu.to_vec()
}

fn write_multiple_coils(pdu: &[u8], bits: &Arc<Mutex<HashMap<u16, bool>>>) -> Vec<u8> {
    let start = u16::from_be_bytes([pdu[1], pdu[2]]);
    let count = u16::from_be_bytes([pdu[3], pdu[4]]);
    let mut map = bits.lock().unwrap();
    for offset in 0..count {
        let byte = pdu[6 + (offset / 8) as usize];
        let value = (byte >> (offset % 8)) & 1 == 1;
        map.insert(start + offset, value);
    }
    // 写多线圈的响应：功能码 + 起始地址 + 数量
    vec![pdu[0], pdu[1], pdu[2], pdu[3], pdu[4]]
}
