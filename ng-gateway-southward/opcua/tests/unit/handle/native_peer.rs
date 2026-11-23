//! Real TCP control evidence against the in-tree native reference server.
//! This peer is not independent-vendor interoperability evidence.

use super::*;
use futures::{pin_mut, StreamExt};
use opcua_client::{SessionActivity, SessionPollResult};
use opcua_nodes::{AccessLevel, Base, NodeInsertTarget, VariableBuilder};
use opcua_server::{
    diagnostics::namespace::NamespaceMetadata,
    node_manager::memory::{simple_node_manager, SimpleNodeManager},
    ServerBuilder, ServerHandle, ANONYMOUS_USER_TOKEN_ID,
};
use opcua_types::admission::shared::SharedDecoded;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    DataTypeId, DataValue, LocalizedText, NodeClass, ObjectId, QualifiedName,
};
use std::sync::atomic::AtomicI32;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time::timeout};

pub(super) struct ControlPeer {
    pub(super) session: SharedDecoded<Session>,
    pub(super) writes: Arc<AtomicUsize>,
    /// Counts actual physical Value reads, excluding keepalive services.
    pub(super) reads: Arc<AtomicUsize>,
    server: ServerHandle,
    server_task: JoinHandle<Result<(), String>>,
    client_task: JoinHandle<anyhow::Result<()>>,
    _directory: tempfile::TempDir,
}

impl ControlPeer {
    pub(super) async fn connect() -> anyhow::Result<Self> {
        let directory = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let url = format!("opc.tcp://127.0.0.1:{port}/");
        let (server, handle) = ServerBuilder::new(
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_name("Native control reference peer")
        .application_uri("urn:server")
        .product_uri("urn:ng-gateway:control-reference")
        .pki_dir(directory.path().join("server"))
        .create_sample_keypair(true)
        .host("127.0.0.1")
        .port(port)
        .discovery_urls(vec![url.clone()])
        .add_endpoint(
            "control",
            (
                "/",
                opcua_crypto::SecurityPolicy::None,
                MessageSecurityMode::None,
                &[ANONYMOUS_USER_TOKEN_ID][..],
            ),
        )
        .with_node_manager(simple_node_manager(
            NamespaceMetadata {
                namespace_uri: "urn:physical-A".into(),
                ..Default::default()
            },
            "physical A",
        ))
        .with_node_manager(simple_node_manager(
            NamespaceMetadata {
                namespace_uri: "urn:physical-B".into(),
                ..Default::default()
            },
            "physical B",
        ))
        .build()
        .map_err(|errors| anyhow::anyhow!("native peer config: {errors:?}"))?;
        let manager = handle
            .node_managers()
            .get_by_name::<SimpleNodeManager>("physical A")
            .ok_or_else(|| anyhow::anyhow!("missing physical node manager"))?;
        let namespace = manager
            .namespaces()
            .iter()
            .find_map(|(index, uri)| (uri == "urn:physical-A").then_some(index))
            .ok_or_else(|| anyhow::anyhow!("missing physical namespace"))?;
        anyhow::ensure!(
            namespace == 2,
            "fixture namespace is {namespace}, expected 2"
        );
        let node = NodeId::new(namespace, "output");
        let writes = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&writes);
        let cell = Arc::new(AtomicI32::new(0));
        let written = Arc::clone(&cell);
        manager.inner().add_write_callback(&node, move |value, _| {
            let Some(Variant::Int32(value)) = value.value else {
                return StatusCode::BadTypeMismatch;
            };
            written.store(value, Ordering::SeqCst);
            observed.fetch_add(1, Ordering::SeqCst);
            StatusCode::Good
        })?;
        let reads = Arc::new(AtomicUsize::new(0));
        let observed_reads = Arc::clone(&reads);
        manager
            .inner()
            .add_read_callback(&node, move |_, _, _, budget| {
                observed_reads.fetch_add(1, Ordering::Release);
                Ok(
                    DecodeScope::new(budget).finish(DataValue::value_only(Variant::Int32(
                        cell.load(Ordering::SeqCst),
                    ))),
                )
            })?;
        {
            let mut space = manager.address_space().write();
            let budget = space.allocation_budget().clone();
            let builder = VariableBuilder::new(
                {
                    Base::new_full(
                        Decoded::cloned(&node, DecodeScope::new(&budget))?,
                        NodeClass::Variable,
                        Decoded::cloned(
                            &QualifiedName::new(namespace, "Output"),
                            DecodeScope::new(&budget),
                        )?,
                        Decoded::cloned(
                            &LocalizedText::new("", "Output"),
                            DecodeScope::new(&budget),
                        )?,
                        None,
                        None,
                        None,
                    )
                }?,
                1,
            )?
            .data_type(DecodeScope::new(&budget).finish(DataTypeId::Int32.into()))?
            .value(DecodeScope::new(&budget).finish(Variant::Int32(0)))?
            .access_level(AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE)
            .user_access_level(AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE)
            .organized_by(&ObjectId::ObjectsFolder.into())?;
            anyhow::ensure!(
                space.insert(builder.try_into()?)?,
                "native variable insertion refused"
            );
        }

        let mut client = ClientBuilder::new(directory.path().join("client"), {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })
        .application_name("Native control test")
        .application_uri("urn:ng-gateway:control-test")
        .create_sample_keypair(false)
        .keep_alive_interval(Duration::from_secs(60))
        .session_retry_limit(0)
        .client()
        .map_err(|errors| anyhow::anyhow!("native client config: {errors:?}"))?;
        let endpoint: EndpointDescription = (
            url.as_str(),
            "None",
            MessageSecurityMode::None,
            UserTokenPolicy::anonymous(),
        )
            .into();
        let (session, event_loop) =
            client.connect_to_endpoint_directly(endpoint, IdentityToken::Anonymous)?;
        let (ready, ready_rx) = oneshot::channel();
        let peer = Self {
            session,
            writes,
            reads,
            server: handle,
            server_task: tokio::spawn(server.run_with(listener)),
            client_task: tokio::spawn(async move {
                let stream = event_loop.enter();
                pin_mut!(stream);
                let mut ready = Some(ready);
                while let Some(event) = stream.next().await {
                    if matches!(
                        event?,
                        SessionPollResult::SessionActivity(SessionActivity::KeepAliveSucceeded)
                    ) {
                        if let Some(ready) = ready.take() {
                            let _ = ready.send(());
                        }
                    }
                }
                Ok(())
            }),
            _directory: directory,
        };
        anyhow::ensure!(
            timeout(Duration::from_secs(10), peer.session.wait_for_connection()).await?,
            "native session did not activate"
        );
        timeout(Duration::from_secs(2), ready_rx).await??;
        namespaces(&peer.session, false)?;
        Ok(peer)
    }

    pub(super) async fn stop(mut self) -> anyhow::Result<()> {
        let disconnected = timeout(Duration::from_secs(3), self.session.disconnect()).await;
        self.server.cancel();
        let client = timeout(Duration::from_secs(3), &mut self.client_task).await;
        let server = timeout(Duration::from_secs(3), &mut self.server_task).await;
        disconnected??;
        client???;
        server??.map_err(anyhow::Error::msg)?;
        Ok(())
    }
}

impl Drop for ControlPeer {
    fn drop(&mut self) {
        self.server.cancel();
        self.client_task.abort();
        self.server_task.abort();
    }
}
