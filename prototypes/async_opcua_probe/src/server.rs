//! Probe server built on async-opcua 0.20.1.
//!
//! Demonstrates a custom `InMemoryNodeManager` that keeps a dynamic value store behind
//! node metadata, validates writes (type + range + access level) and pushes subscription
//! notifications, approximating the planned PointStore <-> AddressSpace bridge.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use opcua::{
    core::sync::RwLock,
    server::{
        address_space::{AccessLevel, AddressSpace, ObjectBuilder, VariableBuilder},
        authenticator::DefaultAuthenticator,
        node_manager::{
            memory::{
                InMemoryNodeManager, InMemoryNodeManagerBuilder, InMemoryNodeManagerImpl,
                InMemoryNodeManagerImplBuilder,
            },
            NodeManagersRef, ParsedReadValueId, RequestContext, ServerContext, WriteNode,
        },
        diagnostics::NamespaceMetadata, CreateMonitoredItem, ServerBuilder, ServerEndpoint,
        ServerHandle, ServerUserToken,
    },
    types::{
        AttributeId, DataTypeId, DataValue, DateTime, MessageSecurityMode, NodeId, ObjectId,
        StatusCode, TimestampsToReturn, Variant, VariableTypeId,
    },
};
use async_trait::async_trait;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

pub const PROBE_NAMESPACE: &str = "urn:opcua-lab:probe";
pub const USER_ID: &str = "probe_user";
pub const USER_NAME: &str = "probe";
pub const USER_PASSWORD: &str = "secret";
pub const ANONYMOUS_ID: &str = "ANONYMOUS";

#[derive(Clone)]
pub struct ProbeShared {
    pub value: Arc<Mutex<f64>>,
    pub read_only: Arc<Mutex<i32>>,
    pub counter: Arc<AtomicI64>,
}

impl Default for ProbeShared {
    fn default() -> Self {
        Self {
            value: Arc::new(Mutex::new(25.0)),
            read_only: Arc::new(Mutex::new(7)),
            counter: Arc::new(AtomicI64::new(0)),
        }
    }
}

#[derive(Clone)]
pub struct ProbeNodeIds {
    pub object: NodeId,
    pub unknown: NodeId,
    pub value: NodeId,
    pub read_only: NodeId,
    pub counter: NodeId,
}

pub struct ProbeNodeManagerImpl {
    namespace_index: u16,
    name: String,
    shared: ProbeShared,
    #[allow(dead_code)]
    node_managers: NodeManagersRef,
}

pub struct ProbeNodeManagerBuilder {
    shared: ProbeShared,
}

impl ProbeNodeManagerBuilder {
    pub fn new(shared: ProbeShared) -> Self {
        Self { shared }
    }
}

impl InMemoryNodeManagerImplBuilder for ProbeNodeManagerBuilder {
    type Impl = ProbeNodeManagerImpl;

    fn build(self, context: ServerContext, address_space: &mut AddressSpace) -> Self::Impl {
        let ns = {
            let mut type_tree = context.type_tree.write();
            let idx = type_tree.namespaces_mut().add_namespace(PROBE_NAMESPACE);
            address_space.add_namespace(PROBE_NAMESPACE, idx);
            idx
        };
        ProbeNodeManagerImpl {
            namespace_index: ns,
            name: "probe".to_owned(),
            shared: self.shared,
            node_managers: context.node_managers.clone(),
        }
    }
}

pub type ProbeNodeManager = InMemoryNodeManager<ProbeNodeManagerImpl>;

#[async_trait]
impl InMemoryNodeManagerImpl for ProbeNodeManagerImpl {
    async fn init(&self, _address_space: &mut AddressSpace, _context: ServerContext) {}

    fn name(&self) -> &str {
        &self.name
    }

    fn namespaces(&self) -> Vec<NamespaceMetadata> {
        vec![NamespaceMetadata {
            is_namespace_subset: Some(false),
            namespace_uri: PROBE_NAMESPACE.to_owned(),
            namespace_index: self.namespace_index,
            ..Default::default()
        }]
    }

    async fn read_values(
        &self,
        _context: &RequestContext,
        address_space: &RwLock<AddressSpace>,
        nodes: &[&ParsedReadValueId],
        max_age: f64,
        timestamps_to_return: TimestampsToReturn,
    ) -> Vec<DataValue> {
        let ids = probe_node_ids(self.namespace_index);
        let now = DateTime::now();
        let mut results = Vec::with_capacity(nodes.len());
        for node in nodes {
            if &node.node_id == &ids.value {
                let value = *self.shared.value.lock().unwrap();
                results.push(DataValue {
                    value: Some(Variant::Double(value)),
                    status: Some(StatusCode::Good),
                    source_timestamp: Some(now),
                    server_timestamp: Some(now),
                    ..Default::default()
                });
            } else if &node.node_id == &ids.read_only {
                let value = *self.shared.read_only.lock().unwrap();
                results.push(DataValue {
                    value: Some(Variant::Int32(value)),
                    status: Some(StatusCode::Good),
                    source_timestamp: Some(now),
                    server_timestamp: Some(now),
                    ..Default::default()
                });
            } else if &node.node_id == &ids.counter {
                let value = self.shared.counter.load(Ordering::Relaxed);
                results.push(DataValue {
                    value: Some(Variant::Int64(value)),
                    status: Some(StatusCode::Good),
                    source_timestamp: Some(now),
                    server_timestamp: Some(now),
                    ..Default::default()
                });
            } else {
                let space = address_space.read();
                results.push(space.read(_context, node, max_age, timestamps_to_return));
            }
        }
        results
    }

    async fn create_value_monitored_items(
        &self,
        context: &RequestContext,
        address_space: &RwLock<AddressSpace>,
        items: &mut [&mut &mut CreateMonitoredItem],
    ) {
        let to_read: Vec<_> = items.iter().map(|r| r.item_to_monitor()).collect();
        let values = self
            .read_values(
                context,
                address_space,
                &to_read,
                0.0,
                TimestampsToReturn::Both,
            )
            .await;
        for (value, item) in values.into_iter().zip(items.iter_mut()) {
            if value.status() == StatusCode::BadNodeIdUnknown {
                item.set_status(StatusCode::BadNodeIdUnknown);
                continue;
            }
            if value.status() != StatusCode::BadAttributeIdInvalid {
                item.set_initial_value(value);
            }
            item.set_status(StatusCode::Good);
        }
    }

    async fn write(
        &self,
        context: &RequestContext,
        address_space: &RwLock<AddressSpace>,
        nodes_to_write: &mut [&mut WriteNode],
    ) -> Result<(), StatusCode> {
        let ids = probe_node_ids(self.namespace_index);
        let mut notifications: Vec<(DataValue, NodeId, AttributeId)> = Vec::new();
        {
            let mut space = address_space.write();
            let type_tree = context.type_tree.read();

            for write in nodes_to_write {
                if let Err(code) = space.validate_node_write(context, write.value(), &*type_tree) {
                    write.set_status(code);
                    continue;
                }
                if write.value().attribute_id != AttributeId::Value {
                    write.set_status(StatusCode::BadNotWritable);
                    continue;
                }
                let Some(value) = write.value().value.value.clone() else {
                    write.set_status(StatusCode::BadTypeMismatch);
                    continue;
                };

                if write.value().node_id == ids.value {
                    match value {
                        Variant::Double(v) if (0.0..=100.0).contains(&v) => {
                            *self.shared.value.lock().unwrap() = v;
                            write.set_status(StatusCode::Good);
                            notifications.push((
                                DataValue::new_now(Variant::Double(v)),
                                ids.value.clone(),
                                AttributeId::Value,
                            ));
                        }
                        Variant::Double(_) => write.set_status(StatusCode::BadOutOfRange),
                        _ => write.set_status(StatusCode::BadTypeMismatch),
                    }
                } else if write.value().node_id == ids.read_only
                    || write.value().node_id == ids.counter
                {
                    write.set_status(StatusCode::BadNotWritable);
                } else {
                    write.set_status(StatusCode::BadNodeIdUnknown);
                }
            }
        }
        if !notifications.is_empty() {
            context.subscriptions.notify_data_change(
                notifications.iter().map(|(dv, id, attr)| (dv.clone(), id, *attr)),
            );
        }
        Ok(())
    }
}

pub fn probe_node_ids(ns: u16) -> ProbeNodeIds {
    ProbeNodeIds {
        object: NodeId::new(ns, 1000u32),
        unknown: NodeId::new(ns, 999_999u32),
        value: NodeId::new(ns, 1001u32),
        read_only: NodeId::new(ns, 1002u32),
        counter: NodeId::new(ns, 1003u32),
    }
}

pub struct RunningProbeServer {
    pub endpoint: String,
    pub secure_endpoint: String,
    pub handle: ServerHandle,
    pub cancel: CancellationToken,
    pub node_ids: ProbeNodeIds,
    pub shared: ProbeShared,
    pub pki_dir: std::path::PathBuf,
    pub server_task: tokio::task::JoinHandle<()>,
    pub ticker_task: tokio::task::JoinHandle<()>,
}

impl RunningProbeServer {
    pub async fn start(pki_dir: std::path::PathBuf, bind_addr: &str) -> anyhow::Result<Self> {
        let listener = TcpListener::bind(bind_addr).await?;
        let port = listener.local_addr()?.port();
        let discovery_url = format!("opc.tcp://127.0.0.1:{port}");

        let shared = ProbeShared::default();
        let cancel = CancellationToken::new();

        let users = {
            let mut users = std::collections::BTreeMap::new();
            users.insert(
                USER_ID.to_owned(),
                ServerUserToken::user_pass(USER_NAME, USER_PASSWORD),
            );
            users
        };
        let authenticator = Arc::new(DefaultAuthenticator::new(users));
        let user_ids = vec![USER_ID.to_owned()];
        let anon_ids = vec![ANONYMOUS_ID.to_owned()];

        let builder = ServerBuilder::new()
            .application_name("async-opcua Probe Server")
            .application_uri("urn:opcua-lab:probe-server")
            .product_uri("urn:opcua-lab:probe")
            .create_sample_keypair(true)
            .certificate_path("own/cert.der")
            .private_key_path("private/private.pem")
            .pki_dir(&pki_dir)
            .trust_client_certs(false)
            .check_cert_time(true)
            .with_authenticator(authenticator)
            .add_user_token(USER_ID, ServerUserToken::user_pass(USER_NAME, USER_PASSWORD))
            .add_endpoint(
                "none",
                ServerEndpoint::new("/", opcua::crypto::SecurityPolicy::None, MessageSecurityMode::None, &anon_ids),
            )
            .add_endpoint(
                "secure",
                ServerEndpoint::new(
                    "/",
                    opcua::crypto::SecurityPolicy::Basic256Sha256,
                    MessageSecurityMode::SignAndEncrypt,
                    &user_ids,
                ),
            )
            .discovery_urls(vec![discovery_url.clone()])
            .token(cancel.clone())
            .with_node_manager(InMemoryNodeManagerBuilder::new(ProbeNodeManagerBuilder::new(
                shared.clone(),
            )));

        let (server, handle) = builder.build().map_err(|e| anyhow::anyhow!(e))?;

        let nm = handle
            .node_managers()
            .get_of_type::<ProbeNodeManager>()
            .ok_or_else(|| anyhow::anyhow!("probe node manager not found"))?;
        let ns = handle
            .get_namespace_index(PROBE_NAMESPACE)
            .ok_or_else(|| anyhow::anyhow!("probe namespace missing"))?;
        let ids = probe_node_ids(ns);

        {
            let mut space = nm.address_space().write();
            ObjectBuilder::new(&ids.object, "Probe", "Probe")
                .organized_by(ObjectId::ObjectsFolder)
                .insert(&mut *space);
            VariableBuilder::new(&ids.value, "Value", "Value")
                .value(Variant::Double(25.0))
                .data_type(DataTypeId::Double)
                .writable()
                .has_type_definition(VariableTypeId::BaseDataVariableType)
                .component_of(ids.object.clone())
                .insert(&mut *space);
            VariableBuilder::new(&ids.read_only, "ReadOnly", "ReadOnly")
                .value(Variant::Int32(7))
                .data_type(DataTypeId::Int32)
                .access_level(AccessLevel::CURRENT_READ)
                .user_access_level(AccessLevel::CURRENT_READ)
                .has_type_definition(VariableTypeId::BaseDataVariableType)
                .component_of(ids.object.clone())
                .insert(&mut *space);
            VariableBuilder::new(&ids.counter, "Counter", "Counter")
                .value(Variant::Int64(0))
                .data_type(DataTypeId::Int64)
                .access_level(AccessLevel::CURRENT_READ)
                .user_access_level(AccessLevel::CURRENT_READ)
                .has_type_definition(VariableTypeId::BaseDataVariableType)
                .component_of(ids.object.clone())
                .insert(&mut *space);
        }

        let server_task = tokio::spawn(async move {
            let _ = server.run_with(listener).await;
        });

        // Wait until the server task has finished initializing its node managers.
        let startup = handle.subscriptions().clone();
        let _ = startup;
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Periodic server-side counter update pushing subscription notifications.
        let ticker_cancel = cancel.clone();
        let ticker_shared = shared.clone();
        let ticker_handle = handle.clone();
        let counter_id = ids.counter.clone();
        let ticker_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(100));
            loop {
                tokio::select! {
                    _ = ticker_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let next = ticker_shared.counter.fetch_add(1, Ordering::Relaxed) + 1;
                        let mut notifier = ticker_handle.subscriptions().data_notifier();
                        notifier.notify(
                            &counter_id,
                            AttributeId::Value,
                            DataValue::new_now(Variant::Int64(next)),
                        );
                    }
                }
            }
        });

        Ok(Self {
            endpoint: format!("{discovery_url}/"),
            secure_endpoint: format!("{discovery_url}/"),
            handle,
            cancel,
            node_ids: ids,
            shared,
            pki_dir,
            server_task,
            ticker_task,
        })
    }

    pub async fn shutdown(self) -> anyhow::Result<()> {
        self.cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), self.server_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), self.ticker_task).await;
        Ok(())
    }
}