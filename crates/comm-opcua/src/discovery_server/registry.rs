//! LDS 注册表：保存 RegisterServer 上报的服务器，支持 TTL 清理与网络发现记录。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use opcua::types::{
    ApplicationDescription, ApplicationType, DateTime, LocalizedText, RegisteredServer,
    ServerOnNetwork, StatusCode, UAString,
};

#[derive(Debug, Clone)]
struct Entry {
    record_id: u32,
    server: RegisteredServer,
    last_seen: Instant,
}

/// 注册表条目的只读快照，供 LDS TUI 展示当前已注册的服务。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredServerEntry {
    pub record_id: u32,
    pub server_uri: String,
    pub product_uri: String,
    pub server_name: String,
    /// `Server` / `Client` / `ClientAndServer` / `DiscoveryServer`。
    pub server_type: &'static str,
    pub discovery_urls: Vec<String>,
    pub last_seen: Instant,
}

/// 注册表状态（由外层 `tokio::sync::Mutex` 保护）。
#[derive(Debug)]
pub struct Registry {
    entries: HashMap<String, Entry>,
    next_record_id: u32,
    last_counter_reset_time: DateTime,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            next_record_id: 0,
            last_counter_reset_time: DateTime::now(),
        }
    }

    pub fn last_counter_reset_time(&self) -> DateTime {
        self.last_counter_reset_time
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 处理一次 RegisterServer；`is_online = false` 表示注销。
    ///
    /// 返回 `Err(StatusCode)` 表示应作为 ServiceFault 返回给客户端。
    pub fn register(
        &mut self,
        server: RegisteredServer,
        now: Instant,
        ttl: Option<Duration>,
        max_servers: usize,
    ) -> Result<(), StatusCode> {
        let uri = server.server_uri.as_ref().trim();
        if uri.is_empty() {
            return Err(StatusCode::BadServerUriInvalid);
        }
        if !server.is_online {
            self.entries.remove(uri);
            return Ok(());
        }
        if let Some(ttl) = ttl {
            self.remove_expired(now, ttl);
        }
        if let Some(entry) = self.entries.get_mut(uri) {
            entry.server = server;
            entry.last_seen = now;
            return Ok(());
        }
        // 容量满时淘汰最早注册的记录，保证新服务器仍可被发现。
        while self.entries.len() >= max_servers.max(1) {
            let Some(oldest_uri) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.record_id)
                .map(|(uri, _)| uri.clone())
            else {
                break;
            };
            self.entries.remove(&oldest_uri);
        }
        let record_id = self.next_record_id.wrapping_add(1).max(1);
        self.next_record_id = record_id;
        self.entries.insert(
            uri.to_owned(),
            Entry {
                record_id,
                server,
                last_seen: now,
            },
        );
        Ok(())
    }

    /// 按 record_id 升序返回当前所有注册记录的只读快照（LDS TUI 数据源）。
    pub fn snapshot(&self) -> Vec<RegisteredServerEntry> {
        let mut entries: Vec<&Entry> = self.entries.values().collect();
        entries.sort_by_key(|entry| entry.record_id);
        entries
            .into_iter()
            .map(|entry| RegisteredServerEntry {
                record_id: entry.record_id,
                server_uri: entry.server.server_uri.as_ref().to_owned(),
                product_uri: entry.server.product_uri.as_ref().to_owned(),
                server_name: display_name(&entry.server).text.to_string(),
                server_type: application_type_label(entry.server.server_type),
                discovery_urls: discovery_urls(&entry.server)
                    .into_iter()
                    .map(|url| url.to_string())
                    .collect(),
                last_seen: entry.last_seen,
            })
            .collect()
    }

    /// 清理超过 TTL 未刷新的记录，返回清理数量。
    pub fn remove_expired(&mut self, now: Instant, ttl: Duration) -> usize {
        if ttl.is_zero() {
            return 0;
        }
        let before = self.entries.len();
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.last_seen) < ttl);
        before - self.entries.len()
    }

    /// FindServers：返回 LDS 自身 + 所有在线注册记录，按 record_id 排序。
    pub fn find_servers(
        &self,
        lds_description: &ApplicationDescription,
        server_uris: Option<&[UAString]>,
    ) -> Vec<ApplicationDescription> {
        let mut entries: Vec<&Entry> = self.entries.values().collect();
        entries.sort_by_key(|entry| entry.record_id);
        let mut servers = Vec::with_capacity(entries.len() + 1);
        servers.push(lds_description.clone());
        servers.extend(
            entries
                .iter()
                .map(|entry| entry_to_application(&entry.server)),
        );
        let Some(filter) = server_uris.filter(|uris| !uris.is_empty()) else {
            return servers;
        };
        servers
            .into_iter()
            .filter(|server| {
                filter
                    .iter()
                    .any(|uri| uri.as_ref() == server.application_uri.as_ref())
            })
            .collect()
    }

    /// FindServersOnNetwork：按 record_id 游标与能力过滤返回注册记录。
    pub fn find_servers_on_network(
        &self,
        starting_record_id: u32,
        max_records_to_return: u32,
        capability_filter: Option<&[UAString]>,
    ) -> Vec<ServerOnNetwork> {
        let mut entries: Vec<&Entry> = self
            .entries
            .values()
            .filter(|entry| entry.record_id > starting_record_id)
            .collect();
        entries.sort_by_key(|entry| entry.record_id);
        let mut records: Vec<ServerOnNetwork> = entries
            .into_iter()
            .filter(|entry| {
                let Some(filter) = capability_filter.filter(|filter| !filter.is_empty()) else {
                    return true;
                };
                let capabilities = record_capabilities(&entry.server);
                filter.iter().all(|wanted| {
                    capabilities
                        .iter()
                        .any(|capability| capability.eq_ignore_ascii_case(wanted.as_ref()))
                })
            })
            .map(|entry| entry_to_network_record(entry.record_id, &entry.server))
            .collect();
        if max_records_to_return > 0 {
            records.truncate(max_records_to_return as usize);
        }
        records
    }
}

fn display_name(server: &RegisteredServer) -> LocalizedText {
    server
        .server_names
        .as_ref()
        .and_then(|names| names.iter().find(|name| !name.text.is_empty()).cloned())
        .unwrap_or_else(|| LocalizedText::new("", server.server_uri.as_ref()))
}

fn discovery_urls(server: &RegisteredServer) -> Vec<UAString> {
    server
        .discovery_urls
        .as_ref()
        .map(|urls| urls.iter().filter(|url| !url.is_empty()).cloned().collect())
        .unwrap_or_default()
}

fn entry_to_application(server: &RegisteredServer) -> ApplicationDescription {
    let urls = discovery_urls(server);
    ApplicationDescription {
        application_uri: server.server_uri.clone(),
        product_uri: server.product_uri.clone(),
        application_name: display_name(server),
        application_type: server.server_type,
        gateway_server_uri: server.gateway_server_uri.clone(),
        discovery_profile_uri: UAString::null(),
        discovery_urls: (!urls.is_empty()).then_some(urls),
    }
}

fn application_type_label(server_type: ApplicationType) -> &'static str {
    match server_type {
        ApplicationType::Server => "Server",
        ApplicationType::Client => "Client",
        ApplicationType::ClientAndServer => "ClientAndServer",
        ApplicationType::DiscoveryServer => "DiscoveryServer",
    }
}

fn record_capabilities(server: &RegisteredServer) -> Vec<String> {
    match server.server_type {
        ApplicationType::Server => vec!["Server".to_owned()],
        ApplicationType::Client => vec!["Client".to_owned()],
        ApplicationType::ClientAndServer => vec!["Client".to_owned(), "Server".to_owned()],
        ApplicationType::DiscoveryServer => vec!["DiscoveryServer".to_owned()],
    }
}

fn entry_to_network_record(record_id: u32, server: &RegisteredServer) -> ServerOnNetwork {
    let names = server.server_names.as_ref();
    let server_name = names
        .and_then(|names| {
            names
                .iter()
                .find(|name| !name.text.is_empty())
                .map(|name| name.text.clone())
        })
        .unwrap_or_else(|| server.server_uri.clone());
    let discovery_url = discovery_urls(server)
        .into_iter()
        .next()
        .unwrap_or_else(|| server.server_uri.clone());
    let capabilities = record_capabilities(server)
        .into_iter()
        .map(UAString::from)
        .collect::<Vec<_>>();
    ServerOnNetwork {
        record_id,
        server_name,
        discovery_url,
        server_capabilities: Some(capabilities),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registered(uri: &str, online: bool) -> RegisteredServer {
        RegisteredServer {
            server_uri: UAString::from(uri),
            product_uri: UAString::from("urn:product"),
            server_names: Some(vec![LocalizedText::new("", "Demo Server")]),
            server_type: ApplicationType::Server,
            discovery_urls: Some(vec![UAString::from("opc.tcp://127.0.0.1:4841")]),
            is_online: online,
            ..Default::default()
        }
    }

    fn lds_description() -> ApplicationDescription {
        ApplicationDescription {
            application_uri: UAString::from("urn:lds"),
            product_uri: UAString::from("urn:lds"),
            application_name: LocalizedText::new("", "LDS"),
            application_type: ApplicationType::DiscoveryServer,
            ..Default::default()
        }
    }

    #[test]
    fn register_find_and_unregister() {
        let mut registry = Registry::new();
        let now = Instant::now();
        registry
            .register(registered("urn:demo", true), now, None, 10)
            .unwrap();
        let servers = registry.find_servers(&lds_description(), None);
        assert_eq!(servers.len(), 2);
        assert_eq!(
            servers[0].application_type,
            ApplicationType::DiscoveryServer
        );
        assert_eq!(servers[1].application_uri.as_ref(), "urn:demo");
        assert_eq!(
            servers[1].discovery_urls.as_ref().unwrap()[0].as_ref(),
            "opc.tcp://127.0.0.1:4841"
        );

        let filtered =
            registry.find_servers(&lds_description(), Some(&[UAString::from("urn:demo")]));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].application_uri.as_ref(), "urn:demo");

        registry
            .register(registered("urn:demo", false), now, None, 10)
            .unwrap();
        let servers = registry.find_servers(&lds_description(), None);
        assert_eq!(servers.len(), 1);
    }

    #[test]
    fn network_records_support_cursor_filter_and_capacity() {
        let mut registry = Registry::new();
        let now = Instant::now();
        registry
            .register(registered("urn:demo1", true), now, None, 2)
            .unwrap();
        registry
            .register(registered("urn:demo2", true), now, None, 2)
            .unwrap();
        registry
            .register(registered("urn:demo3", true), now, None, 2)
            .unwrap();
        assert_eq!(registry.len(), 2);
        let records = registry.find_servers_on_network(0, 0, None);
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|record| record.record_id >= 2));
        assert!(
            records
                .iter()
                .all(|record| record.server_name.as_ref() == "Demo Server")
        );

        let filtered = registry.find_servers_on_network(0, 0, Some(&[UAString::from("Server")]));
        assert_eq!(filtered.len(), 2);
        let filtered = registry.find_servers_on_network(0, 0, Some(&[UAString::from("Client")]));
        assert!(filtered.is_empty());
        let cursor = records[0].record_id;
        let next = registry.find_servers_on_network(cursor, 0, None);
        assert_eq!(next.len(), 1);
        let limited = registry.find_servers_on_network(0, 1, None);
        assert_eq!(limited.len(), 1);
    }

    #[test]
    fn expired_entries_are_removed() {
        let mut registry = Registry::new();
        let now = Instant::now();
        registry
            .register(registered("urn:old", true), now, None, 10)
            .unwrap();
        let later = now + Duration::from_secs(61);
        assert_eq!(registry.remove_expired(later, Duration::from_secs(60)), 1);
        assert!(registry.is_empty());
    }

    #[test]
    fn snapshot_lists_entries_in_registration_order() {
        let mut registry = Registry::new();
        let now = Instant::now();
        assert!(registry.snapshot().is_empty());
        registry
            .register(registered("urn:demo1", true), now, None, 10)
            .unwrap();
        registry
            .register(registered("urn:demo2", true), now, None, 10)
            .unwrap();
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].record_id, 1);
        assert_eq!(snapshot[0].server_uri, "urn:demo1");
        assert_eq!(snapshot[0].server_name, "Demo Server");
        assert_eq!(snapshot[0].server_type, "Server");
        assert_eq!(snapshot[0].discovery_urls, vec!["opc.tcp://127.0.0.1:4841"]);
        assert_eq!(snapshot[1].record_id, 2);
        assert_eq!(snapshot[1].server_uri, "urn:demo2");

        registry
            .register(registered("urn:demo1", false), now, None, 10)
            .unwrap();
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].server_uri, "urn:demo2");
    }

    #[test]
    fn empty_server_uri_is_rejected() {
        let mut registry = Registry::new();
        let error = registry
            .register(registered("  ", true), Instant::now(), None, 10)
            .unwrap_err();
        assert_eq!(error, StatusCode::BadServerUriInvalid);
    }
}
