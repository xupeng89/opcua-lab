//! Probe client built on async-opcua 0.20.1.

use std::{
    sync::Arc,
    time::Duration,
};

use opcua::{
    client::{
        Client, ClientBuilder, IdentityToken, MonitoredItem, OnSubscriptionNotification, Session,
    },
    crypto::{CertificateStore, SecurityPolicy},
    types::{
        AttributeId, BrowseDescription, BrowseDirection, DataValue, EndpointDescription,
        MessageSecurityMode, NodeId, ReadValueId, ReferenceTypeId, StatusCode, TimestampsToReturn,
        UserTokenPolicy, Variant, WriteValue,
    },
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub struct ProbeClient {
    client: Client,
    pub session: Arc<Session>,
    pub event_handle: tokio::task::JoinHandle<()>,
    pub cancel: CancellationToken,
}

#[derive(Clone, Debug)]
pub struct DataChangeEvent {
    pub node_id: NodeId,
    pub value: DataValue,
}

struct ChannelCallbacks {
    tx: mpsc::Sender<DataChangeEvent>,
}

impl OnSubscriptionNotification for ChannelCallbacks {
    fn on_data_value(&mut self, notification: DataValue, item: &MonitoredItem) {
        let _ = self.tx.try_send(DataChangeEvent {
            node_id: item.item_to_monitor().node_id.clone(),
            value: notification,
        });
    }
}

pub fn build_client(pki_dir: &std::path::Path, trust_server: bool) -> anyhow::Result<Client> {
    ClientBuilder::new()
        .application_name("async-opcua Probe Client")
        .application_uri("urn:opcua-lab:probe-client")
        .create_sample_keypair(true)
        .certificate_path("own/cert.der")
        .private_key_path("private/private.pem")
        .pki_dir(pki_dir)
        .trust_server_certs(trust_server)
        .verify_server_certs(true)
        .session_retry_limit(2)
        .session_retry_initial(Duration::from_millis(100))
        .session_retry_max(Duration::from_millis(500))
        .request_timeout(Duration::from_secs(5))
        .client()
        .map_err(|e| anyhow::anyhow!(e.join("; ")))
}

impl ProbeClient {
    pub async fn connect(
        mut client: Client,
        endpoint_url: &str,
        policy: SecurityPolicy,
        mode: MessageSecurityMode,
        identity: IdentityToken,
    ) -> anyhow::Result<Self> {
        let endpoint: EndpointDescription = (
            endpoint_url,
            policy.to_str(),
            mode,
            UserTokenPolicy::anonymous(),
        )
            .into();
        let (session, event_loop) = client
            .connect_to_matching_endpoint(endpoint, identity)
            .await?;
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let event_handle = tokio::spawn(async move {
            tokio::select! {
                _ = token.cancelled() => {}
                _ = event_loop.run() => {}
            }
        });
        let connected = tokio::time::timeout(
            Duration::from_secs(5),
            session.wait_for_connection(),
        )
        .await
        .unwrap_or(false);
        if !connected {
            cancel.cancel();
            event_handle.abort();
            return Err(anyhow::anyhow!(
                "session failed to connect (certificate/auth/endpoint error; see logs)"
            ));
        }
        Ok(Self {
            client,
            session,
            event_handle,
            cancel,
        })
    }

    pub async fn disconnect(self) -> anyhow::Result<()> {
        let _ = self.session.disconnect().await;
        self.cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.event_handle).await;
        let _ = &self.client;
        Ok(())
    }

    pub async fn read_value(&self, node_id: &NodeId) -> anyhow::Result<DataValue> {
        let results = self
            .session
            .read(
                &[ReadValueId {
                    node_id: node_id.clone(),
                    attribute_id: AttributeId::Value as u32,
                    ..Default::default()
                }],
                TimestampsToReturn::Both,
                0.0,
            )
            .await?;
        results
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("empty read result"))
    }

    pub async fn write_double(&self, node_id: &NodeId, value: f64) -> anyhow::Result<StatusCode> {
        let results = self
            .session
            .write(&[WriteValue {
                node_id: node_id.clone(),
                attribute_id: AttributeId::Value as u32,
                value: DataValue::new_now(Variant::Double(value)),
                ..Default::default()
            }])
            .await?;
        results
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("empty write result"))
    }

    pub async fn browse_children(&self, node_id: &NodeId) -> anyhow::Result<Vec<(String, NodeId)>> {
        let results = self
            .session
            .browse(
                &[BrowseDescription {
                    node_id: node_id.clone(),
                    browse_direction: BrowseDirection::Forward,
                    reference_type_id: ReferenceTypeId::HierarchicalReferences.into(),
                    include_subtypes: true,
                    node_class_mask: 0,
                    result_mask: 63,
                }],
                100,
                None,
            )
            .await?;
        let mut out = Vec::new();
        for result in results {
            for reference in result.references.unwrap_or_default() {
                out.push((
                    reference.browse_name.name.as_ref().to_string(),
                    reference.node_id.node_id.clone(),
                ));
            }
        }
        Ok(out)
    }

    pub async fn subscribe(
        &self,
        node_ids: Vec<NodeId>,
    ) -> anyhow::Result<(u32, mpsc::Receiver<DataChangeEvent>, Vec<StatusCode>)> {
        let (tx, rx) = mpsc::channel(64);
        let sub_id = self
            .session
            .create_subscription(
                Duration::from_millis(100),
                100,
                20,
                1000,
                0,
                true,
                ChannelCallbacks { tx },
            )
            .await?;
        let res = self
            .session
            .create_monitored_items(
                sub_id,
                TimestampsToReturn::Both,
                node_ids.into_iter().map(Into::into).collect(),
            )
            .await?;
        let statuses = res.iter().map(|r| r.result.status_code).collect();
        Ok((sub_id, rx, statuses))
    }
}

/// Transfer the server certificate into a client's trusted directory, demonstrating
/// explicit trust (no trust-all fallback).
pub fn trust_certificate(target_pki: &std::path::Path, cert_path: &std::path::Path) -> anyhow::Result<()> {
    let trusted = target_pki.join("trusted");
    std::fs::create_dir_all(&trusted)?;
    let cert = CertificateStore::read_cert(cert_path).map_err(|e| anyhow::anyhow!(e))?;
    let name = CertificateStore::cert_file_name(&cert);
    std::fs::copy(cert_path, trusted.join(name))?;
    Ok(())
}

