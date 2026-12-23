//! mDNS / DNS-SD 发现占位实现。
//!
//! async-opcua 0.20.1 未提供 mDNS 发现/广告能力；本模块保留原有类型与 API 形状，
//! 明确返回“不支持”，避免上层静默得到空列表误判为“没有设备”。

use crate::client::discovery::EndpointInfo;
use anyhow::{Result, bail};
use std::time::Duration;

pub use comm_config::MdnsConfig;

#[derive(Clone, Debug)]
pub struct MdnsDevice {
    pub instance: String,
    pub endpoint: String,
    pub host: String,
    pub port: u16,
    pub endpoints: Vec<EndpointInfo>,
}

impl MdnsDevice {
    pub fn policy_label(&self) -> String {
        self.endpoints
            .first()
            .map(EndpointInfo::policy_label)
            .unwrap_or_else(|| "未知策略".to_owned())
    }

    pub fn summary(&self) -> String {
        format!(
            "{}  [{} / {}:{}]",
            self.endpoint, self.instance, self.host, self.port
        )
    }
}

#[derive(Clone, Debug)]
pub struct MdnsReport {
    pub service_type: String,
    pub first_match: Option<Duration>,
    pub window: Duration,
    pub devices: Vec<MdnsDevice>,
}

impl MdnsReport {
    pub fn summary(&self) -> String {
        let timing = match self.first_match {
            Some(first) => format!(
                "first {} / window {}",
                human_duration(first),
                human_duration(self.window)
            ),
            None => format!("no match / window {}", human_duration(self.window)),
        };
        format!(
            "mDNS {} → {} device(s), {timing}",
            self.service_type,
            self.devices.len()
        )
    }
}

fn human_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1000 {
        format!("{millis}ms")
    } else {
        format!("{:.1}s", duration.as_secs_f64())
    }
}

pub async fn browse_mdns(config: &MdnsConfig, _endpoint_timeout: Duration) -> Result<MdnsReport> {
    let _ = (config.service_type(), config.timeout());
    bail!("async-opcua 0.20.1 未提供 mDNS/DNS-SD 浏览能力，当前版本不支持 mDNS 发现")
}

#[derive(Clone, Debug)]
pub struct MdnsRegistration {
    endpoint: String,
}

impl MdnsRegistration {
    pub fn register(config: &MdnsConfig, _endpoint: &str, _application: &str) -> Result<Self> {
        let _ = config;
        bail!("async-opcua 0.20.1 未提供 mDNS/DNS-SD 广告能力，当前版本不支持 mDNS 广告")
    }

    pub fn fullname(&self) -> &str {
        &self.endpoint
    }

    pub fn service_type(&self) -> &str {
        "_opcua-tcp._tcp.local."
    }
}

pub fn register_servers(connections: &comm_config::OpcuaConnections) -> Vec<MdnsRegistration> {
    let _ = connections;
    Vec::new()
}
