//! 对着真实 broker 跑一遍 MQTT 桥接。
//!
//! ```sh
//! # 先起一个 broker（任选其一）
//! docker run -d --name mosq -p 1883:1883 eclipse-mosquitto:2 \
//!   mosquitto -c /mosquitto-no-auth.conf
//!
//! cargo run -p comm-mqtt --example bridge -- --broker 127.0.0.1:1883
//! ```
//!
//! 启动后会：
//! - 每 200ms 更新三个模拟点位，桥接按 200ms 合并后发布到 `<prefix>/points/*`；
//! - 订阅 `<prefix>/set/*`，可以用下面的命令回写，观察闭环：
//!
//! ```sh
//! mosquitto_pub -h 127.0.0.1 -t dtsp/demo/set/Process.Pressure -m '{"value":2.5}'
//! ```
//!
//! 每 5 秒打印一次统计（published / written / rejected / reconnects）。

use comm_config::{MqttConfig, MqttRole};
use comm_core::{PointMetadata, PointStore, PointValue};
use comm_mqtt::{MqttConnection, spawn};
use std::sync::Arc;
use std::time::Duration;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut broker = "127.0.0.1".to_string();
    let mut port = 1883u16;
    let mut prefix = "dtsp/demo".to_string();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--broker" => {
                let value = args.next().unwrap_or_default();
                if let Some((host, raw_port)) = value.rsplit_once(':') {
                    broker = host.to_string();
                    port = raw_port.parse()?;
                } else {
                    broker = value;
                }
            }
            "--prefix" => prefix = args.next().unwrap_or(prefix),
            other => anyhow::bail!("未知参数 {other}；用法: --broker host:port --prefix <topic>"),
        }
    }

    let store = Arc::new(PointStore::new(256));
    for (id, value) in [
        ("Process.Pressure", PointValue::Double(1.6)),
        ("Process.Temperature", PointValue::Double(25.0)),
        ("Process.Motor.Running", PointValue::Boolean(true)),
    ] {
        store.register(id, value)?;
        // 允许 MQTT 侧写入。
        store.register_metadata(
            id.to_string(),
            PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                ..PointMetadata::default()
            },
        )?;
    }

    let connection = MqttConnection {
        id: "demo".into(),
        role: MqttRole::Both,
        config: MqttConfig {
            broker,
            port,
            client_id: "comm-mqtt-demo".into(),
            keep_alive_secs: 30,
            topic_prefix: prefix,
            qos: 1,
            retain: false,
            flush_interval_ms: Some(200),
            username: None,
            password: None,
            tls: None,
        },
    };

    let handle = spawn(Arc::clone(&store), connection)?;
    println!("[demo] 桥接已启动，Ctrl-C 退出");

    let mut ticker = tokio::time::interval(Duration::from_millis(200));
    let mut report = tokio::time::interval(Duration::from_secs(5));
    let mut step = 0u64;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = ticker.tick() => {
                step += 1;
                let pressure = 1.6 + (step as f64 % 20.0) * 0.05;
                let _ = store.update("Process.Pressure", PointValue::Double(pressure));
                let _ = store.update("Process.Temperature", PointValue::Double(25.0 + (step % 10) as f64 * 0.1));
                let _ = store.update("Process.Motor.Running", PointValue::Boolean(step % 4 < 2));
            }
            _ = report.tick() => {
                println!("[demo] {:?}", handle.stats());
            }
        }
    }

    handle.shutdown().await;
    Ok(())
}
