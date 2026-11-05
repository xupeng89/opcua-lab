//! 配置热重载：文件指纹、变更判定与等待。
//!
//! open62541 没有运行中换证书或重建地址空间的 API，安全文件或点位配置变化后
//! 只能重建 UA_Server；本模块只负责"何时需要重建"，不负责重建本身。

use crate::security::SecuritySettings;
use comm_config::OpcuaConnections;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

/// 证书/私钥文件的轻量指纹：修改时间（纳秒）与文件大小。
fn file_stamp(path: &Path) -> Option<(u128, u64)> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((modified, metadata.len()))
}

/// 收集需要监听变更的安全文件：服务端证书、私钥，以及信任/CRL 目录中的文件。
/// open62541 没有运行中换证书或信任列表的 API，变更后只能重建 UA_Server。
fn security_stamp(connections: &OpcuaConnections) -> Vec<(PathBuf, Option<(u128, u64)>)> {
    let mut stamps = Vec::new();

    for connection in connections.iter() {
        let Ok(security) = SecuritySettings::from_config(&connection.opcua) else {
            continue;
        };
        if !security.is_secure() {
            continue;
        }

        for path in [security.certificate, security.private_key]
            .into_iter()
            .flatten()
        {
            stamps.push((path.clone(), file_stamp(&path)));
        }

        for dir in [security.trust_list, security.crl_list]
            .into_iter()
            .flatten()
        {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_file())
                .map(|path| {
                    let stamp = file_stamp(&path);
                    (path, stamp)
                })
                .collect::<Vec<_>>();
            // read_dir 顺序不稳定，排序后比较才能避免误判。
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            stamps.extend(entries);
        }
    }

    stamps
}

pub(crate) fn wait_for_file_change_or_shutdown(
    connections: &OpcuaConnections,
    points_path: Option<&Path>,
    server_path: Option<&Path>,
    baseline: &Baseline,
    shutdown: &AtomicBool,
) {
    while !shutdown.load(Ordering::Relaxed) {
        if baseline
            .changed(connections, points_path, server_path)
            .is_some()
        {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReloadKind {
    Security,
    Points,
    Server,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Baseline {
    security: Vec<(PathBuf, Option<(u128, u64)>)>,
    points: Option<(u128, u64)>,
    server: Option<(u128, u64)>,
}

impl Baseline {
    pub(crate) fn current(
        connections: &OpcuaConnections,
        points_path: Option<&Path>,
        server_path: Option<&Path>,
    ) -> Self {
        Self {
            security: security_stamp(connections),
            points: points_path.and_then(file_stamp),
            server: server_path.and_then(file_stamp),
        }
    }

    pub(crate) fn changed(
        &self,
        connections: &OpcuaConnections,
        points_path: Option<&Path>,
        server_path: Option<&Path>,
    ) -> Option<ReloadKind> {
        // server.toml 可能改变证书路径，先处理它，后续指纹按新配置计算。
        if server_path.and_then(file_stamp) != self.server {
            return Some(ReloadKind::Server);
        }
        if security_stamp(connections).as_slice() != self.security.as_slice() {
            return Some(ReloadKind::Security);
        }
        if points_path.and_then(file_stamp) != self.points {
            return Some(ReloadKind::Points);
        }
        None
    }
}
