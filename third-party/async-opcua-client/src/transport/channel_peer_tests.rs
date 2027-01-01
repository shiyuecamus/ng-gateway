//! Native deadline regressions against a real TCP OPC UA reference server.
//! Built-in peers share async-opcua-core. The explicitly ignored C peer test
//! uses fixed open62541 separately; none of these tests claim certification.

use crate::{
    services::{write::Write, CreateMonitoredItems, CreateSubscription, Read},
    ClientBuilder, IdentityToken, Session, SessionActivity, SessionPollResult,
    SubscriptionCallbacks, UARequest,
};
use futures::{pin_mut, FutureExt, StreamExt};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::{
    comms::{chunker::Chunker, sequence_number::SequenceNumberHandle},
    messages::{Message, OutboundMessage},
    RequestMessage, ResponseMessage,
};
use opcua_crypto::{CertificateStore, SecurityPolicy, X509Data};
use opcua_nodes::{AccessLevel, Base, NodeInsertTarget, VariableBuilder};
use opcua_server::{
    diagnostics::namespace::NamespaceMetadata,
    node_manager::memory::{simple_node_manager, SimpleNodeManager},
    ServerBuilder, ANONYMOUS_USER_TOKEN_ID,
};
use opcua_types::admission::{cloning::AdmittedClone, DecodeScope, Decoded};
use opcua_types::session::SessionAuthenticationToken;
use opcua_types::{
    ApplicationDescription, ApplicationType, ByteString, CreateSessionResponse, DataTypeId,
    EndpointDescription, LocalizedText, MessageSecurityMode, MonitoredItemCreateRequest, NodeClass,
    NodeId, ObjectId, QualifiedName, ReadValueId, StatusCode, TimestampsToReturn, UserTokenPolicy,
    Variant, WriteValue,
};
use std::{
    io::Cursor,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    time::timeout,
};

const SERVER_URI: &str = "urn:ng-gateway:deadline-reference-server";
const CLIENT_URI: &str = "urn:ng-gateway:deadline-reference-client";
const NODE_URI: &str = "urn:ng-gateway:deadline-test-nodes";

/// Build the actual native peer variable from its manager's original domain.
fn insert_variable(
    manager: &SimpleNodeManager,
    id: &NodeId,
    name: &str,
    data_type: DataTypeId,
    value: Variant,
    access: AccessLevel,
) -> anyhow::Result<()> {
    let mut space = manager.address_space().write();
    let budget = space.allocation_budget().clone();
    let (rank, dimensions) = match &value {
        Variant::Array(array) => match array.dimensions() {
            Some(dimensions) => {
                let scope = DecodeScope::new(&budget);
                let mut owned = scope.vector::<u32>(dimensions.len())?;
                owned.extend_from_slice(dimensions);
                (i32::try_from(dimensions.len())?, Some(scope.finish(owned)))
            }
            None => (1, None),
        },
        _ => (-1, None),
    };
    let builder = VariableBuilder::new(
        {
            Base::new_full(
                Decoded::cloned(id, DecodeScope::new(&budget))?,
                NodeClass::Variable,
                Decoded::<QualifiedName>::try_from((
                    id.namespace,
                    name,
                    DecodeScope::new(&budget),
                ))?,
                Decoded::<LocalizedText>::try_from(("", name, DecodeScope::new(&budget)))?,
                None,
                None,
                None,
            )
        }?,
        1,
    )?
    .data_type(DecodeScope::new(&budget).finish(data_type.into()))?
    .value_rank(rank)?
    .array_dimensions(dimensions)?
    .data_value(Decoded::cloned(
        &opcua_types::DataValue::value_only(value),
        DecodeScope::new(&budget),
    )?)?
    .access_level(access)
    .user_access_level(access)
    .organized_by(&ObjectId::ObjectsFolder.into())?;
    anyhow::ensure!(
        space.insert(builder.try_into()?)?,
        "native peer variable insertion refused"
    );
    Ok(())
}

fn certificate(
    path: &Path,
    uri: &str,
    kind: ApplicationType,
) -> anyhow::Result<(CertificateStore, opcua_crypto::X509)> {
    let description = ApplicationDescription {
        application_uri: uri.into(),
        product_uri: uri.into(),
        application_name: uri.into(),
        application_type: kind,
        ..Default::default()
    };
    let data: X509Data = (
        description,
        Some(vec!["127.0.0.1".into(), "localhost".into()]),
    )
        .into();
    let (store, cert, key) =
        CertificateStore::new_with_x509_data(path, false, None, None, Some(data), {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        });
    anyhow::ensure!(
        key.is_some(),
        "certificate fixture did not create a private key"
    );
    Ok((
        store,
        cert.ok_or_else(|| anyhow::anyhow!("certificate fixture did not create its certificate"))?,
    ))
}

async fn write(
    session: &Session,
    node: &NodeId,
    deadline: Instant,
) -> Result<(), opcua_types::Error> {
    let response = Write::new(session)
        .nodes_to_write(vec![WriteValue::value_attr(
            node.clone(),
            Variant::Int32(42),
        )])
        .deadline(deadline)
        .send(session.channel())
        .await?;
    assert_eq!(response.results, Some(vec![StatusCode::Good]));
    Ok(())
}

/// Observe the actual native service status without permitting an unbounded retry loop.
#[derive(Clone)]
struct ObserveBrowseRejection {
    calls: Arc<AtomicUsize>,
}
impl crate::RequestRetryPolicy for ObserveBrowseRejection {
    fn get_next_delay(&mut self, status: StatusCode) -> Option<Duration> {
        if status == StatusCode::BadTooManyOperations {
            self.calls.fetch_add(1, Ordering::SeqCst);
        }
        None
    }
}

enum PollControl {
    Pause {
        paused: oneshot::Sender<()>,
        resume: oneshot::Receiver<()>,
    },
    Stop,
}

/// Exercise real pagination, explicit release, cancellation and the still-active native session.
async fn exercise_browse_owner_wire(session: &Session, native_server: bool) -> anyhow::Result<()> {
    let description = opcua_types::BrowseDescription {
        node_id: ObjectId::ObjectsFolder.into(),
        browse_direction: opcua_types::BrowseDirection::Forward,
        reference_type_id: opcua_types::ReferenceTypeId::HierarchicalReferences.into(),
        include_subtypes: true,
        node_class_mask: 0,
        result_mask: opcua_types::BrowseResultMaskFlags::all().bits(),
    };
    let first = crate::session::Browse::new(session)
        .nodes_to_browse(vec![description.clone()])
        .max_references_per_node(1)
        .send(session.channel())
        .await?;
    let results = first
        .results
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("initial Browse omitted results"))?;
    anyhow::ensure!(
        results.len() == 1 && results[0].status_code.is_good(),
        "initial Browse failed"
    );
    anyhow::ensure!(
        !results[0].continuation_point.is_null_or_empty(),
        "reference peer did not paginate ObjectsFolder"
    );
    if native_server {
        // Inspect the raw response so the producer-conformance assertion cannot be normalized away.
        let released = crate::session::BrowseNext::new(session)
            .continuation_point(results[0].continuation_point.clone())
            .release_continuation_points(true)
            .send(session.channel())
            .await?;
        anyhow::ensure!(
            released.results.as_ref().is_none_or(Vec::is_empty)
                && released.diagnostic_infos.as_ref().is_none_or(Vec::is_empty),
            "native release response must have empty results and diagnosticInfos"
        );
    } else {
        session
            .release_browse_continuations(std::slice::from_ref(&results[0].continuation_point))
            .await?;
    }
    // Service acceptance alone is insufficient evidence of server resource retirement.
    let stale = session
        .browse_next(std::slice::from_ref(&results[0].continuation_point))
        .await?;
    anyhow::ensure!(
        stale.len() == 1 && stale[0].status_code == StatusCode::BadContinuationPointInvalid,
        "released continuation remained usable"
    );
    drop(stale);
    drop(first);
    let deadline = Instant::now() + Duration::from_secs(10);
    let pages = session
        .browser()
        .handler(crate::browser::NoneBrowserPolicy)
        .max_references_per_node(1)
        .max_nodes_per_request(1)
        .run(vec![description.clone()], deadline);
    pin_mut!(pages);
    let mut references = 0usize;
    while let Some(batch) = timeout(
        deadline.saturating_duration_since(Instant::now()),
        pages.next(),
    )
    .await?
    {
        let batch = batch?;
        for result in batch.iter() {
            anyhow::ensure!(result.status().is_good(), "paginated Browse status failed");
            anyhow::ensure!(
                result.references().len() <= 1,
                "peer exceeded requested references"
            );
            references += result.references().len();
        }
    }
    anyhow::ensure!(references > 1, "browser did not follow continuation pages");
    let collected = session
        .browser()
        .handler(crate::browser::NoneBrowserPolicy)
        .max_references_per_node(1)
        .max_nodes_per_request(1)
        .run_into_result(
            vec![description.clone()],
            Instant::now() + Duration::from_secs(10),
        )
        .await?;
    anyhow::ensure!(
        collected.reference_count() == references && collected.nodes().count() > 1,
        "collected native graph lost paginated reference identity"
    );
    let root = opcua_types::ExpandedNodeId::from(NodeId::from(ObjectId::ObjectsFolder));
    anyhow::ensure!(
        collected
            .references(&root, opcua_types::BrowseDirection::Forward)?
            .count()
            == references,
        "collected native adjacency lost the original forward references"
    );
    drop(collected);
    let cancellation = tokio_util::sync::CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let cancelled = session
        .browser()
        .handler(crate::browser::NoneBrowserPolicy)
        .max_references_per_node(1)
        .max_nodes_per_request(1)
        .token(cancellation.clone())
        .run(vec![description], deadline);
    pin_mut!(cancelled);
    let first = timeout(Duration::from_secs(5), cancelled.next())
        .await?
        .ok_or_else(|| anyhow::anyhow!("cancelled browser omitted first page"))??;
    anyhow::ensure!(!first.is_empty(), "cancelled browser first batch was empty");
    drop(first);
    cancellation.cancel();
    let terminal = timeout(Duration::from_secs(5), cancelled.next()).await?;
    anyhow::ensure!(
        matches!(terminal, Some(Err(error)) if error.status() == StatusCode::BadRequestCancelledByClient),
        "cancelled browser did not report BadRequestCancelledByClient"
    );
    anyhow::ensure!(
        timeout(Duration::from_secs(5), cancelled.next())
            .await?
            .is_none(),
        "cancelled browser did not terminate after reporting cancellation"
    );
    let after = Read::new(session)
        .node(NodeId::from(opcua_types::VariableId::ServerServerStatusState).into())
        .deadline(Instant::now() + Duration::from_secs(5))
        .send(session.channel())
        .await?;
    anyhow::ensure!(
        after
            .results
            .as_ref()
            .is_some_and(|values| values.len() == 1
                && values[0].status.unwrap_or(StatusCode::Good).is_good()),
        "Read after browser cleanup failed"
    );
    Ok(())
}

async fn exercise(mode: MessageSecurityMode, policy: SecurityPolicy) -> anyhow::Result<()> {
    let _certificate_cpu = crate::CERTIFICATE_PEER_TEST_CPU.lock().await;
    let pki = tempfile::tempdir()?;
    let server_path = pki.path().join("server");
    let client_path = pki.path().join("client");
    let (server_store, server_cert) =
        certificate(&server_path, SERVER_URI, ApplicationType::Server)?;
    let (client_store, client_cert) =
        certificate(&client_path, CLIENT_URI, ApplicationType::Client)?;
    std::fs::write(
        server_store
            .trusted_certs_dir()
            .join(CertificateStore::cert_file_name(&client_cert)?.as_str()),
        client_cert.as_der(),
    )?;
    std::fs::write(
        client_store
            .trusted_certs_dir()
            .join(CertificateStore::cert_file_name(&server_cert)?.as_str()),
        server_cert.as_der(),
    )?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let url = format!("opc.tcp://127.0.0.1:{port}/");
    let mut limits = opcua_server::Limits::default();
    limits.operational.max_nodes_per_browse = 1;
    let (server, server_handle) = ServerBuilder::new(
        ng_gateway_runtime::admission::ByteBudget::try_new(
            ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout")
                .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("server fixture root admission"),
    )
    .limits(limits)
    .application_name("Deadline reference peer")
    .application_uri(SERVER_URI)
    .product_uri(SERVER_URI)
    .pki_dir(&server_path)
    .create_sample_keypair(false)
    .trust_client_certs(false)
    .host("127.0.0.1")
    .port(port)
    .discovery_urls(vec![url.clone()])
    .add_endpoint("test", ("/", policy, mode, &[ANONYMOUS_USER_TOKEN_ID][..]))
    .max_secure_channel_token_lifetime_ms(2000)
    .with_node_manager(simple_node_manager(
        NamespaceMetadata {
            namespace_uri: NODE_URI.into(),
            ..Default::default()
        },
        "deadline nodes",
    ))
    .build()
    .map_err(|errors| anyhow::anyhow!("server config: {errors:?}"))?;
    let manager = server_handle
        .node_managers()
        .get_of_type::<SimpleNodeManager>()
        .ok_or_else(|| anyhow::anyhow!("missing node manager"))?;
    let ns = manager
        .namespaces()
        .iter()
        .find_map(|(index, uri)| (uri == NODE_URI).then_some(index))
        .ok_or_else(|| anyhow::anyhow!("missing namespace"))?;
    let node = NodeId::new(ns, "write-counter");
    let count = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&count);
    manager.inner().add_write_callback(&node, move |_, _| {
        observed.fetch_add(1, Ordering::SeqCst);
        StatusCode::Good
    })?;
    insert_variable(
        &manager,
        &node,
        "Counter",
        DataTypeId::Int32,
        Variant::Int32(0),
        AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE,
    )?;
    // This value exceeds the negotiated receive chunk size in every security mode.
    let fragmented_node = NodeId::new(ns, "fragmented-value");
    insert_variable(
        &manager,
        &fragmented_node,
        "Fragmented",
        DataTypeId::String,
        Variant::from("x".repeat(20_000)),
        AccessLevel::CURRENT_READ,
    )?;
    let server_task = tokio::spawn(server.run_with(listener));
    let result = async {
        let mut client = ClientBuilder::new(&client_path, {
let root = ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
ng_gateway_runtime::admission::ByteBudget::try_new(root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES).expect("test quota total")).expect("test budget admission")
}).application_name("Deadline client").application_uri(CLIENT_URI).product_uri(CLIENT_URI)
            .create_sample_keypair(false).trust_server_certs(false).verify_server_certs(true)
            .max_incoming_chunk_size(8192)
            .channel_lifetime(2000).session_retry_limit(0).client().map_err(|errors| anyhow::anyhow!("client config: {errors:?}"))?;
        let endpoint: EndpointDescription = (url.as_str(), policy.to_str(), mode, UserTokenPolicy::anonymous()).into();
        let (session, event_loop) = timeout(Duration::from_secs(10), client.connect_to_matching_endpoint(endpoint, IdentityToken::Anonymous)).await??;
        let (control, mut controls) = mpsc::channel(1);
        let (first_keep_alive, keep_alive_ready) = oneshot::channel();
        let loop_task = tokio::spawn(async move {
            let stream = event_loop.enter();
            pin_mut!(stream);
            let mut first_keep_alive = Some(first_keep_alive);
            loop {
                tokio::select! { biased;
                    command = controls.recv() => match command {
                        Some(PollControl::Pause { paused, resume }) => { let _ = paused.send(()); let _ = resume.await; },
                        Some(PollControl::Stop) | None => break,
                    },
                    event = stream.next() => match event {
                        Some(Ok(SessionPollResult::SessionActivity(SessionActivity::KeepAliveSucceeded))) => {
                            if let Some(ready) = first_keep_alive.take() { let _ = ready.send(()); }
                        },
                        Some(Ok(_)) => {},
                        other => return Err(anyhow::anyhow!("native event loop ended: {other:?}")),
                    },
                }
            }
            Ok(())
        });
        let assertions = async {
            anyhow::ensure!(timeout(Duration::from_secs(10), session.wait_for_connection()).await?, "session did not activate");
            // The immediate keep-alive tick owns an ordinary Read slot until its
            // observer accepts the reply. Saturation starts from that real event.
            timeout(Duration::from_secs(2), keep_alive_ready).await??;
            let fragmented = Read::new(&session)
                .node(fragmented_node.clone().into())
                .deadline(Instant::now() + Duration::from_secs(2))
                .send(session.channel()).await?;
            let values = fragmented.results.as_ref().ok_or_else(|| anyhow::anyhow!("fragmented Read omitted its results"))?;
            assert_eq!(values.len(), 1);
            assert_eq!(values[0].value, Some(Variant::String("x".repeat(20_000).into())));
            write(&session, &node, Instant::now() + Duration::from_secs(2)).await?;
            assert_eq!(count.load(Ordering::SeqCst), 1);
            // A prepared native control owns admission but has no queue entry.
            let prepared = Write::new(&session)
                .node(WriteValue::value_attr(node.clone(), Variant::Int32(99)))
                .deadline(Instant::now() + Duration::from_secs(2))
                .prepare(session.channel()).await?;
            Read::new(&session).node(node.clone().into())
                .deadline(Instant::now() + Duration::from_secs(2))
                .send(session.channel()).await?;
            assert_eq!(count.load(Ordering::SeqCst), 1, "preparation sent a governed Write");
            drop(prepared);
            // A cancelled observer does not release request payloads retained by
            // the unpolled native transport queue.
            let (admission_paused, admission_ready) = oneshot::channel();
            let (admission_resume, admission_resumed) = oneshot::channel();
            control.send(PollControl::Pause { paused: admission_paused, resume: admission_resumed }).await?;
            admission_ready.await?;
            anyhow::ensure!(!session.channel().secure_channel.read().should_renew_security_token(), "request-ownership fixture entered renewal before saturation");
            for index in 0..64 {
                let mut queued = Box::pin(Read::new(&session).node(node.clone().into())
                    .deadline(Instant::now() + Duration::from_secs(10)).send(session.channel()));
                let polled = queued.as_mut().now_or_never();
                anyhow::ensure!(polled.is_none(), "service request {index} was not queued: {polled:?}");
                drop(queued);
            }
            if let Some(sender) = session.channel().request_send.read().as_ref() {
                println!("actual retained native queue before reclamation: {}", sender.queue_len());
            }
            let mut overflow = Box::pin(Read::new(&session).node(node.clone().into())
                .deadline(Instant::now() + Duration::from_secs(10)).send(session.channel()));
            let rejected = matches!(overflow.as_mut().now_or_never(), Some(Err(ref error)) if error.status() == StatusCode::BadTcpNotEnoughResources);
            drop(overflow);
            let mut governed = Box::pin(Write::new(&session)
                .node(WriteValue::value_attr(node.clone(), Variant::Int32(99)))
                .deadline(Instant::now() + Duration::from_secs(2))
                .prepare(session.channel()));
            let write_rejected_before_grant = matches!(governed.as_mut().now_or_never(), Some(Err(ref error)) if error.status() == StatusCode::BadTcpNotEnoughResources);
            drop(governed);
            assert!(write_rejected_before_grant, "native control admission did not reject before an SDK grant could run");
            admission_resume.send(()).map_err(|_| anyhow::anyhow!("native transport pause owner disappeared"))?;
            timeout(Duration::from_secs(2), async {
                loop {
                    let result = Read::new(&session).node(node.clone().into())
                        .deadline(Instant::now() + Duration::from_secs(1)).send(session.channel()).await;
                    if matches!(result, Err(ref error) if error.status() == StatusCode::BadTcpNotEnoughResources) {
                        tokio::task::yield_now().await;
                    } else { break result; }
                }
            }).await??;
            anyhow::ensure!(rejected, "cancelled caller futures freed pending-request capacity while 64 native queue owners still retained their payloads");
            assert_eq!(count.load(Ordering::SeqCst), 1, "admission probe executed a control");
            let sid = session.create_subscription(
                CreateSubscription::new(&session).deadline(Instant::now() + Duration::from_secs(2)),
                {let callback_budget=session.encoding_context().read().allocation_budget().clone();crate::callback::SubscriptionCallback::build(DecodeScope::new(&callback_budget),|scope|SubscriptionCallbacks::new(scope,|_| {}, |_, _| {}, |_, _| {}))?},
            ).await?;
            let empty_method = timeout(Duration::from_secs(2), session.call_get_monitored_items(sid)).await??;
            assert!(empty_method.0.is_empty() && empty_method.1.is_empty(),
                "actual empty GetMonitoredItems result changed its array contract");
            drop(empty_method);
            // Pausing the actual native transport keeps a live caller's request queued.
            let (paused, ready) = oneshot::channel();
            let (resume, resumed) = oneshot::channel();
            control.send(PollControl::Pause { paused, resume: resumed }).await?;
            ready.await?;
            assert!(matches!(session.create_subscription(
                CreateSubscription::new(&session).deadline(Instant::now() + Duration::from_millis(60)),
                {let callback_budget=session.encoding_context().read().allocation_budget().clone();crate::callback::SubscriptionCallback::build(DecodeScope::new(&callback_budget),|scope|SubscriptionCallbacks::new(scope,|_| {}, |_, _| {}, |_, _| {}))?},
            ).await, Err(ref error) if error.status() == StatusCode::BadTimeout));
            assert!(matches!(session.create_monitored_items(
                CreateMonitoredItems::new(sid, &session)
                    .items_to_create({
                        let budget=session.encoding_context().read().allocation_budget().clone();
                        let scope=DecodeScope::new(&budget);
                        let mut items=scope.vector::<MonitoredItemCreateRequest>(1)?;
                        items.push(node.try_clone(&scope)?.into());
                        scope.finish(items)
                    })
                    .timestamps_to_return(TimestampsToReturn::Both)
                    .deadline(Instant::now() + Duration::from_millis(60)),
            ).await, Err(ref error) if error.status() == StatusCode::BadTimeout));
            {
                let subscriptions = session.subscription_state().lock();
                assert_eq!(subscriptions.len(), 1);
                let subscription = subscriptions.get(sid).ok_or_else(|| anyhow::anyhow!("subscription owner lost"))?;
                assert_eq!(subscription.monitored_items().count(), 0, "abandoned pre-insertion leaked a monitored item");
            }
            assert!(matches!(write(&session, &node, Instant::now() + Duration::from_millis(60)).await, Err(error) if error.status()==StatusCode::BadTimeout));
            let cancelled_session = session.clone();
            let cancelled_node = node.clone();
            let cancelled = tokio::spawn(async move { write(&cancelled_session, &cancelled_node, Instant::now() + Duration::from_secs(2)).await });
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancelled.abort();
            assert!(cancelled.await.is_err_and(|error| error.is_cancelled()));
            resume.send(()).map_err(|_| anyhow::anyhow!("transport pause owner disappeared"))?;
            write(&session, &node, Instant::now() + Duration::from_secs(2)).await?;
            assert_eq!(count.load(Ordering::SeqCst), 2, "expired or cancelled queued request reached the peer");
            let monitored = session.create_monitored_items(
                CreateMonitoredItems::new(sid, &session)
                    .items_to_create({
                        let budget=session.encoding_context().read().allocation_budget().clone();
                        let scope=DecodeScope::new(&budget);
                        let mut items=scope.vector::<MonitoredItemCreateRequest>(1)?;
                        items.push(node.try_clone(&scope)?.into());
                        scope.finish(items)
                    })
                    .timestamps_to_return(TimestampsToReturn::Both)
                    .deadline(Instant::now() + Duration::from_secs(2)),
            ).await?;
            assert_eq!(monitored.len(), 1);
            assert!(monitored[0].result.status_code.is_good());
            let method_result = timeout(Duration::from_secs(2), session.call_get_monitored_items(sid)).await??;
            assert_eq!(method_result.0.as_slice(), &[monitored[0].result.monitored_item_id],
                "actual method response lost its server monitored-item identity");
            assert_eq!(method_result.1.len(), 1, "actual client-handle result count differs");
            drop(method_result);
            assert!(matches!(timeout(Duration::from_secs(2),
                session.call_get_monitored_items(u32::MAX)).await?, Err(ref error) if error.status() == StatusCode::BadSubscriptionIdInvalid),
                "actual method rejection lost its operation status");
            Read::new(&session).node(node.clone().into())
                .deadline(Instant::now() + Duration::from_secs(2)).send(session.channel()).await?;
            let (channel_id, token_id) = { let secure = session.channel().secure_channel.read(); (secure.secure_channel_id(), secure.token_id()) };
            // The stack uses a wall clock to decide renewal, so this is real elapsed time.
            timeout(Duration::from_secs(3), async {
                loop {
                    if session.channel().secure_channel.read().should_renew_security_token() { break; }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await?;
            let renewal_owner = session.channel().issue_channel_lock.lock().await;
            assert!(matches!(write(&session, &node, Instant::now() + Duration::from_millis(60)).await, Err(error) if error.status()==StatusCode::BadTimeout));
            drop(renewal_owner);
            write(&session, &node, Instant::now() + Duration::from_secs(2)).await?;
            assert_eq!(count.load(Ordering::SeqCst), 3, "expired request behind renewal reached the peer");
            {
                let secure = session.channel().secure_channel.read();
                assert_eq!(secure.secure_channel_id(), channel_id, "renewal must not be a reconnect");
                assert_ne!(secure.token_id(), token_id, "a successful write must use the renewed token");
            }
            let rejected_browses = Arc::new(AtomicUsize::new(0));
            let rejected = crate::browser::Browser::new(&session,
                crate::browser::NoneBrowserPolicy,
                ObserveBrowseRejection { calls: Arc::clone(&rejected_browses) })
                .max_nodes_per_request(2)
                .run(vec![opcua_types::BrowseDescription {
                    node_id: ObjectId::ObjectsFolder.into(),
                    browse_direction: opcua_types::BrowseDirection::Forward,
                    ..Default::default()
                }, opcua_types::BrowseDescription {
                    node_id: ObjectId::RootFolder.into(),
                    browse_direction: opcua_types::BrowseDirection::Forward,
                    ..Default::default()
                }], Instant::now()+Duration::from_secs(2));
            pin_mut!(rejected);
            let failure = timeout(Duration::from_secs(3), rejected.next()).await?
                .ok_or_else(|| anyhow::anyhow!("Browse rejection was silently omitted"))?;
            anyhow::ensure!(matches!(failure, Err(error) if error.status()==StatusCode::BadTooManyOperations),
                "Browse service failure lost its actual status");
            assert_eq!(rejected_browses.load(Ordering::SeqCst), 1,
                "native Browse service error bypassed the caller retry policy");
            exercise_browse_owner_wire(&session, true).await?;
            write(&session, &node, Instant::now()+Duration::from_secs(2)).await?;
            assert_eq!(count.load(Ordering::SeqCst), 4, "Write after browser cleanup failed");
            Ok::<_, anyhow::Error>(())
        }.await;
        session.disable_reconnects();
        let sent = control.send(PollControl::Stop).await;
        let stopped = timeout(Duration::from_secs(3), loop_task).await;
        assertions?;
        sent?;
        stopped???;
        Ok::<_, anyhow::Error>(())
    }.await;
    server_handle.cancel();
    let stopped = timeout(Duration::from_secs(3), server_task).await;
    result?;
    stopped??.map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tokio::test]
async fn real_tcp_none_enforces_queue_cancellation_deadline_and_token_renewal() -> anyhow::Result<()>
{
    exercise(MessageSecurityMode::None, SecurityPolicy::None).await
}
#[tokio::test]
async fn real_tcp_sign_enforces_queue_cancellation_deadline_and_token_renewal() -> anyhow::Result<()>
{
    exercise(MessageSecurityMode::Sign, SecurityPolicy::Basic256Sha256).await
}
#[tokio::test]
async fn real_tcp_sign_and_encrypt_enforces_queue_cancellation_deadline_and_token_renewal(
) -> anyhow::Result<()> {
    exercise(
        MessageSecurityMode::SignAndEncrypt,
        SecurityPolicy::Basic256Sha256,
    )
    .await
}

#[tokio::test]
async fn real_tcp_aes128_sha256_rsa_oaep_activates_writes_and_renews() -> anyhow::Result<()> {
    exercise(
        MessageSecurityMode::SignAndEncrypt,
        SecurityPolicy::Aes128Sha256RsaOaep,
    )
    .await
}

#[tokio::test]
async fn real_tcp_aes256_sha256_rsa_pss_activates_writes_and_renews() -> anyhow::Result<()> {
    exercise(
        MessageSecurityMode::SignAndEncrypt,
        SecurityPolicy::Aes256Sha256RsaPss,
    )
    .await
}

/// Exercise real service and Publish boundaries independently of queue-saturation timing.
async fn exercise_ranges(mode: MessageSecurityMode) -> anyhow::Result<()> {
    let _certificate_cpu = crate::CERTIFICATE_PEER_TEST_CPU.lock().await;
    let pki = tempfile::tempdir()?;
    let server_path = pki.path().join("server");
    let client_path = pki.path().join("client");
    let (server_store, server_cert) =
        certificate(&server_path, SERVER_URI, ApplicationType::Server)?;
    let (client_store, client_cert) =
        certificate(&client_path, CLIENT_URI, ApplicationType::Client)?;
    std::fs::write(
        server_store
            .trusted_certs_dir()
            .join(CertificateStore::cert_file_name(&client_cert)?.as_str()),
        client_cert.as_der(),
    )?;
    std::fs::write(
        client_store
            .trusted_certs_dir()
            .join(CertificateStore::cert_file_name(&server_cert)?.as_str()),
        server_cert.as_der(),
    )?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let url = format!("opc.tcp://127.0.0.1:{port}/");
    let policy = if mode == MessageSecurityMode::None {
        SecurityPolicy::None
    } else {
        SecurityPolicy::Basic256Sha256
    };
    let (server, handle) = ServerBuilder::new(
        ng_gateway_runtime::admission::ByteBudget::try_new(
            ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout")
                .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("server fixture root admission"),
    )
    .application_name("Range reference peer")
    .application_uri(SERVER_URI)
    .product_uri(SERVER_URI)
    .pki_dir(&server_path)
    .create_sample_keypair(false)
    .trust_client_certs(false)
    .host("127.0.0.1")
    .port(port)
    .discovery_urls(vec![url.clone()])
    .add_endpoint("test", ("/", policy, mode, &[ANONYMOUS_USER_TOKEN_ID][..]))
    .with_node_manager(simple_node_manager(
        NamespaceMetadata {
            namespace_uri: NODE_URI.into(),
            ..Default::default()
        },
        "range nodes",
    ))
    .build()
    .map_err(|errors| anyhow::anyhow!("range peer config: {errors:?}"))?;
    let manager = handle
        .node_managers()
        .get_of_type::<SimpleNodeManager>()
        .ok_or_else(|| anyhow::anyhow!("missing range node manager"))?;
    let ns = manager
        .namespaces()
        .iter()
        .find_map(|(index, uri)| (uri == NODE_URI).then_some(index))
        .ok_or_else(|| anyhow::anyhow!("missing range namespace"))?;
    let matrix = NodeId::new(ns, "matrix");
    let text = NodeId::new(ns, "text");
    let bytes = NodeId::new(ns, "bytes");
    let initial = Variant::try_from(((0_i32..16).collect::<Vec<_>>(), vec![4, 4]))?;
    for (id, name, data_type, value) in [
        (&matrix, "Matrix", DataTypeId::Int32, initial.clone()),
        (
            &text,
            "Text",
            DataTypeId::String,
            Variant::from("水位😀abc"),
        ),
        (
            &bytes,
            "Bytes",
            DataTypeId::ByteString,
            Variant::from(ByteString::from(vec![0_u8, 1, 2, 3])),
        ),
    ] {
        insert_variable(
            &manager,
            id,
            name,
            data_type,
            value,
            AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE,
        )?;
    }
    let server_task = tokio::spawn(server.run_with(listener));
    let outcome = async {
        let mut client = ClientBuilder::new(&client_path, {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })
        .application_name("Range client")
        .application_uri(CLIENT_URI)
        .product_uri(CLIENT_URI)
        .create_sample_keypair(false)
        .trust_server_certs(false)
        .verify_server_certs(true)
        .session_retry_limit(0)
        .client()
        .map_err(|errors| anyhow::anyhow!("range client config: {errors:?}"))?;
        let endpoint: EndpointDescription = (
            url.as_str(),
            policy.to_str(),
            mode,
            UserTokenPolicy::anonymous(),
        )
            .into();
        let (session, event_loop) = timeout(
            Duration::from_secs(10),
            client.connect_to_matching_endpoint(endpoint, IdentityToken::Anonymous),
        )
        .await??;
        let poll = tokio::spawn(event_loop.run());
        let checks = async {
            anyhow::ensure!(
                timeout(Duration::from_secs(10), session.wait_for_connection()).await?,
                "range session did not activate"
            );
            let requests = [
                (&matrix, "1:2,0:1"),
                (&matrix, "3:2"),
                (&matrix, ""),
                (&text, "0"),
                (&bytes, "1:2"),
            ]
            .into_iter()
            .map(|(id, range)| ReadValueId {
                index_range: range.into(),
                ..ReadValueId::from(id.clone())
            })
            .collect();
            let response = Read::new(&session)
                .nodes_to_read(requests)
                .deadline(Instant::now() + Duration::from_secs(5))
                .send(session.channel())
                .await?;
            let results = response
                .results
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("range Read omitted values"))?;
            anyhow::ensure!(results.len() == 5, "range Read cardinality");
            let selected = Variant::try_from((vec![4_i32, 5, 8, 9], vec![2, 2]))?;
            anyhow::ensure!(
                results[0].value.as_ref() == Some(&selected),
                "matrix selection: {:?}",
                results[0]
            );
            anyhow::ensure!(
                results[1].status() == StatusCode::BadIndexRangeInvalid,
                "invalid range was not an operation error"
            );
            anyhow::ensure!(
                results[2].value.as_ref() == Some(&initial),
                "mixed valid Read lost its value"
            );
            anyhow::ensure!(
                results[3].value == Some(Variant::from("水")),
                "Unicode scalar range"
            );
            anyhow::ensure!(
                results[4].value == Some(Variant::from(ByteString::from(vec![1_u8, 2]))),
                "octet range"
            );
            let replacement = Variant::try_from((vec![40_i32, 50, 80, 90], vec![2, 2]))?;
            let mut writes = Vec::new();
            for (id, range, value) in [
                (&matrix, "3:2", Variant::from(vec![99_i32])),
                (&matrix, "1:2,0:1", Variant::from(vec![99_i32])),
                (&matrix, "1:2,0:1", replacement.clone()),
                (&text, "1:2", Variant::from("AB")),
                (
                    &bytes,
                    "1:2",
                    Variant::from(ByteString::from(vec![9_u8, 8])),
                ),
            ] {
                let mut write = WriteValue::value_attr(id.clone(), value);
                write.index_range = range.into();
                writes.push(write);
            }
            let reply = Write::new(&session)
                .nodes_to_write(writes)
                .deadline(Instant::now() + Duration::from_secs(5))
                .send(session.channel())
                .await?;
            anyhow::ensure!(
                reply.results
                    == Some(vec![
                        StatusCode::BadIndexRangeInvalid,
                        StatusCode::BadIndexRangeDataMismatch,
                        StatusCode::Good,
                        StatusCode::Good,
                        StatusCode::Good
                    ]),
                "range Write statuses: {:?}",
                reply.results
            );
            let readback = Read::new(&session)
                .nodes_to_read(vec![
                    matrix.clone().into(),
                    text.clone().into(),
                    bytes.clone().into(),
                ])
                .deadline(Instant::now() + Duration::from_secs(5))
                .send(session.channel())
                .await?
                .try_map(|response| response.results.ok_or(StatusCode::BadUnexpectedError))
                .map_err(|status| anyhow::anyhow!("missing range readback: {status}"))?;
            let expected = Variant::try_from((
                vec![0_i32, 1, 2, 3, 40, 50, 6, 7, 80, 90, 10, 11, 12, 13, 14, 15],
                vec![4, 4],
            ))?;
            anyhow::ensure!(
                readback[0].value == Some(expected),
                "exact matrix write readback"
            );
            anyhow::ensure!(
                readback[1].value == Some(Variant::from("水ABabc")),
                "exact text write readback"
            );
            anyhow::ensure!(
                readback[2].value == Some(Variant::from(ByteString::from(vec![0_u8, 9, 8, 3]))),
                "exact octet write readback"
            );
            let (samples, mut received) = mpsc::channel(16);
            let sid = session
                .create_subscription(
                    CreateSubscription::new(&session)
                        .deadline(Instant::now() + Duration::from_secs(5)),
                    {
                        let callback_budget = session
                            .encoding_context()
                            .read()
                            .allocation_budget()
                            .clone();
                        crate::callback::SubscriptionCallback::build(
                            DecodeScope::new(&callback_budget),
                            |scope| {
                                SubscriptionCallbacks::new(
                                    scope,
                                    |_| {},
                                    move |value, _| {
                                        assert!(
                                            samples.try_send(value.clone()).is_ok(),
                                            "bounded range notification observer overflow"
                                        );
                                    },
                                    |_, _| {},
                                )
                            },
                        )?
                    },
                )
                .await?;
            let mut valid: MonitoredItemCreateRequest = matrix.clone().into();
            valid.item_to_monitor.index_range = "1:2,0:1".into();
            let mut invalid = valid.clone();
            invalid.item_to_monitor.index_range = "3:2".into();
            let monitored = session
                .create_monitored_items(
                    CreateMonitoredItems::new(sid, &session)
                        .items_to_create({
                            let budget = session
                                .encoding_context()
                                .read()
                                .allocation_budget()
                                .clone();
                            let scope = DecodeScope::new(&budget);
                            let mut items = scope.vector::<MonitoredItemCreateRequest>(2)?;
                            items.push(invalid.try_clone(&scope)?);
                            items.push(valid.try_clone(&scope)?);
                            scope.finish(items)
                        })
                        .deadline(Instant::now() + Duration::from_secs(5)),
                )
                .await?;
            anyhow::ensure!(
                monitored[0].result.status_code == StatusCode::BadIndexRangeInvalid
                    && monitored[1].result.status_code.is_good(),
                "monitored range validation"
            );
            let notification = timeout(Duration::from_secs(5), received.recv())
                .await?
                .ok_or_else(|| anyhow::anyhow!("missing selected notification"))?;
            anyhow::ensure!(
                notification.value == Some(replacement),
                "range applied more than once to initial Publish: {notification:?}"
            );
            let later = Variant::try_from((vec![41_i32, 51, 81, 91], vec![2, 2]))?;
            let mut update = WriteValue::value_attr(matrix.clone(), later.clone());
            update.index_range = "1:2,0:1".into();
            let reply = Write::new(&session)
                .node(update)
                .deadline(Instant::now() + Duration::from_secs(5))
                .send(session.channel())
                .await?;
            anyhow::ensure!(
                reply.results == Some(vec![StatusCode::Good]),
                "indexed monitored update"
            );
            let notification = timeout(Duration::from_secs(5), received.recv())
                .await?
                .ok_or_else(|| anyhow::anyhow!("missing updated selected notification"))?;
            anyhow::ensure!(
                notification.value == Some(later),
                "range applied more than once to updated Publish: {notification:?}"
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
        session.disable_reconnects();
        let disconnected = session.disconnect().await;
        let stopped = timeout(Duration::from_secs(3), poll).await;
        checks.map_err(|error| {
            error.context(format!(
                "range event loop termination: {stopped:?}; disconnect: {disconnected:?}"
            ))
        })?;
        disconnected?;
        stopped??;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    handle.cancel();
    let stopped = timeout(Duration::from_secs(3), server_task).await;
    outcome?;
    stopped??.map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tokio::test]
async fn real_tcp_none_preserves_range_service_and_notification_contracts() -> anyhow::Result<()> {
    exercise_ranges(MessageSecurityMode::None).await
}

#[tokio::test]
#[ignore = "requires the fixed independent open62541 range-server executable"]
async fn independent_c_peer_preserves_matrix_ranges_and_session_after_rejection(
) -> anyhow::Result<()> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let executable = std::env::var("NG_OPCUA_RANGE_C_SERVER")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let mut peer = tokio::process::Command::new(executable)
        .arg(port.to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let result = async {
        let stdout = peer
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("C peer stdout missing"))?;
        let mut lines = BufReader::new(stdout).lines();
        timeout(Duration::from_secs(10), async {
            let mut bytes = 0_usize;
            while let Some(line) = lines.next_line().await? {
                bytes += line.len();
                anyhow::ensure!(
                    bytes <= 1_048_576,
                    "C peer startup evidence exceeded its limit"
                );
                if line.contains("\"event\":\"ready\"") {
                    return Ok::<_, anyhow::Error>(());
                }
            }
            Err(anyhow::anyhow!("C peer ended before readiness"))
        })
        .await??;
        let pki = tempfile::tempdir()?;
        let mut client = ClientBuilder::new(pki.path(), {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })
        .application_name("Independent range client")
        .application_uri("urn:ng:range-independent-client")
        .product_uri(CLIENT_URI)
        .create_sample_keypair(true)
        .trust_server_certs(true)
        .verify_server_certs(true)
        .session_retry_limit(0)
        .client()
        .map_err(|errors| anyhow::anyhow!("C peer client config: {errors:?}"))?;
        let url = format!("opc.tcp://127.0.0.1:{port}/");
        let endpoint: EndpointDescription = (
            url.as_str(),
            SecurityPolicy::None.to_str(),
            MessageSecurityMode::None,
            UserTokenPolicy::anonymous(),
        )
            .into();
        let (session, event_loop) = timeout(
            Duration::from_secs(10),
            client.connect_to_matching_endpoint(endpoint, IdentityToken::Anonymous),
        )
        .await??;
        let poll = tokio::spawn(event_loop.run());
        let checks = async {
            anyhow::ensure!(
                timeout(Duration::from_secs(10), session.wait_for_connection()).await?,
                "independent C session did not activate"
            );
            let namespaces = session
                .read_namespace_array(std::time::Instant::now() + Duration::from_secs(10))
                .await?;
            let ns = namespaces
                .get_index("urn:ng:range-reference")
                .ok_or_else(|| anyhow::anyhow!("independent namespace identity missing"))?;
            exercise_browse_owner_wire(&session, false).await?;
            let matrix = NodeId::new(ns, "matrix");
            let requests = ["1:2,0:1", "3:2", ""]
                .into_iter()
                .map(|range| ReadValueId {
                    index_range: range.into(),
                    ..ReadValueId::from(matrix.clone())
                })
                .collect();
            let reply = Read::new(&session)
                .nodes_to_read(requests)
                .deadline(Instant::now() + Duration::from_secs(5))
                .send(session.channel())
                .await?;
            let values = reply
                .results
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("C range response omitted values"))?;
            anyhow::ensure!(values.len() == 3, "C range read result cardinality");
            anyhow::ensure!(
                values[0].value == Some(Variant::try_from((vec![4_i32, 5, 8, 9], vec![2, 2]))?),
                "independent C matrix selection"
            );
            anyhow::ensure!(
                values[1].status() == StatusCode::BadIndexRangeInvalid,
                "C invalid syntax operation status"
            );
            let initial = Variant::try_from(((0_i32..16).collect::<Vec<_>>(), vec![4, 4]))?;
            anyhow::ensure!(
                values[2].value.as_ref() == Some(&initial),
                "valid operation after invalid range"
            );
            let mut short = WriteValue::value_attr(matrix.clone(), Variant::from(vec![99_i32]));
            short.index_range = "1:2,0:1".into();
            let status = Write::new(&session)
                .node(short)
                .deadline(Instant::now() + Duration::from_secs(5))
                .send(session.channel())
                .await?
                .try_map(|response| response.results.ok_or(StatusCode::BadUnexpectedError))
                .map_err(|status| {
                    anyhow::anyhow!("missing independent short-write status: {status}")
                })?;
            anyhow::ensure!(
                status.len() == 1 && status[0].is_bad(),
                "C must reject incomplete range input"
            );
            let unchanged = Read::new(&session)
                .node(matrix.clone().into())
                .deadline(Instant::now() + Duration::from_secs(5))
                .send(session.channel())
                .await?
                .try_map(|response| response.results.ok_or(StatusCode::BadUnexpectedError))
                .map_err(|status| {
                    anyhow::anyhow!("missing independent unchanged readback: {status}")
                })?;
            anyhow::ensure!(
                unchanged[0].value.as_ref() == Some(&initial),
                "rejected C range write changed the target"
            );
            let replacement = Variant::try_from((vec![40_i32, 50, 80, 90], vec![2, 2]))?;
            let mut write = WriteValue::value_attr(matrix.clone(), replacement.clone());
            write.index_range = "1:2,0:1".into();
            let result = Write::new(&session)
                .node(write)
                .deadline(Instant::now() + Duration::from_secs(5))
                .send(session.channel())
                .await?;
            anyhow::ensure!(
                result.results == Some(vec![StatusCode::Good]),
                "independent exact matrix write"
            );
            let (samples, mut received) = mpsc::channel(16);
            let sid = session
                .create_subscription(
                    CreateSubscription::new(&session)
                        .deadline(Instant::now() + Duration::from_secs(5)),
                    {
                        let callback_budget = session
                            .encoding_context()
                            .read()
                            .allocation_budget()
                            .clone();
                        crate::callback::SubscriptionCallback::build(
                            DecodeScope::new(&callback_budget),
                            |scope| {
                                SubscriptionCallbacks::new(
                                    scope,
                                    |_| {},
                                    move |value, _| {
                                        assert!(
                                            samples.try_send(value.clone()).is_ok(),
                                            "independent observation overflow"
                                        );
                                    },
                                    |_, _| {},
                                )
                            },
                        )?
                    },
                )
                .await?;
            let mut item: MonitoredItemCreateRequest = matrix.into();
            item.item_to_monitor.index_range = "1:2,0:1".into();
            let created = session
                .create_monitored_items(
                    CreateMonitoredItems::new(sid, &session)
                        .items_to_create({
                            let budget = session
                                .encoding_context()
                                .read()
                                .allocation_budget()
                                .clone();
                            let scope = DecodeScope::new(&budget);
                            let mut items = scope.vector::<MonitoredItemCreateRequest>(1)?;
                            items.push(item.try_clone(&scope)?);
                            scope.finish(items)
                        })
                        .deadline(Instant::now() + Duration::from_secs(5)),
                )
                .await?;
            anyhow::ensure!(
                created[0].result.status_code.is_good(),
                "independent monitored range creation"
            );
            let value = timeout(Duration::from_secs(5), received.recv())
                .await?
                .ok_or_else(|| anyhow::anyhow!("missing independent range Publish"))?;
            anyhow::ensure!(
                value.value == Some(replacement),
                "independent range notification: {value:?}"
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
        session.disable_reconnects();
        let disconnected = session.disconnect().await;
        let stopped = timeout(Duration::from_secs(3), poll).await;
        checks?;
        disconnected?;
        stopped??;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if peer.try_wait()?.is_none() {
        peer.kill().await?;
    }
    let _ = peer.wait().await?;
    result
}

#[tokio::test]
async fn real_tcp_sign_preserves_range_service_and_notification_contracts() -> anyhow::Result<()> {
    exercise_ranges(MessageSecurityMode::Sign).await
}

#[tokio::test]
async fn real_tcp_sign_and_encrypt_preserves_range_service_and_notification_contracts(
) -> anyhow::Result<()> {
    exercise_ranges(MessageSecurityMode::SignAndEncrypt).await
}

#[test]
fn native_session_identity_cache_keeps_credit_after_original_reply_is_dropped() -> anyhow::Result<()>
{
    let root97 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root97.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let directory = tempfile::tempdir()?;
    let client = ClientBuilder::new(directory.path(), budget.clone())
        .application_name("Retained session identity")
        .application_uri("urn:ng:retained-session-identity")
        .product_uri(CLIENT_URI)
        .client()
        .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
    let endpoint =
        DecodeScope::new(&budget).finish(EndpointDescription::from("opc.tcp://127.0.0.1:4840/"));
    let channel = client
        .session_builder()
        .connect_to_endpoint_directly(endpoint)?
        .build_channel(Arc::clone(client.certificate_store()))?;
    channel.secure_channel.write().install_security_token(
        opcua_types::ChannelSecurityToken {
            channel_id: 1,
            token_id: 1,
            created_at: opcua_types::DateTime::now(),
            revised_lifetime: 600_000,
        },
        &ByteString::null(),
    )?;
    let response: ResponseMessage = CreateSessionResponse {
        server_nonce: ByteString::from([0x5a; 32].as_slice()),
        session_id: NodeId::new(2, "session".repeat(256)),
        authentication_token: SessionAuthenticationToken::new(
            &NodeId::new(2, ByteString::from(vec![0xa5; 3072])),
            &budget,
        )?,
        ..Default::default()
    }
    .into();
    let chunks = {
        let secure = channel.secure_channel.read();
        Chunker::encode(
            SequenceNumberHandle::new(true),
            1,
            0,
            0,
            0,
            &secure,
            &response,
        )?
    };
    drop(response);
    let decoded = {
        let secure = channel.secure_channel.read();
        Chunker::decode::<ResponseMessage>(chunks.iter(), &secure, None)?
    };
    drop(chunks);
    let ResponseMessage::CreateSession(response) = decoded.as_ref() else {
        anyhow::bail!("decoded fixture lost its native CreateSession type");
    };
    channel.update_from_created_session(
        channel.begin_session_creation()?,
        &response.session_id,
        &response.server_nonce,
        &response.server_certificate,
        &response.authentication_token,
    )?;
    assert!(budget.used_bytes() >= 4096 + ByteBudget::control_bytes().expect("root layout"));
    drop(decoded);
    assert!(
        budget.used_bytes() >= 4096 + ByteBudget::control_bytes().expect("root layout"),
        "native cached authentication token outlived all of its original byte credit"
    );
    drop(channel);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn native_session_identity_replacement_is_atomic_and_refusal_preserves_the_old_owner(
) -> anyhow::Result<()> {
    let root98 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root98.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let directory = tempfile::tempdir()?;
    let client = ClientBuilder::new(directory.path(), budget.clone())
        .application_name("Atomic session identity")
        .application_uri("urn:ng:atomic-session-identity")
        .product_uri(CLIENT_URI)
        .client()
        .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
    let endpoint =
        DecodeScope::new(&budget).finish(EndpointDescription::from("opc.tcp://127.0.0.1:4840/"));
    let channel = client
        .session_builder()
        .connect_to_endpoint_directly(endpoint)?
        .build_channel(Arc::clone(client.certificate_store()))?;
    let old_id = NodeId::new(2, "first-session");
    let old_token = SessionAuthenticationToken::new(
        &NodeId::new(2, ByteString::from(vec![0x11; 256])),
        &budget,
    )?;
    channel.update_from_created_session(
        channel.begin_session_creation()?,
        &old_id,
        &ByteString::from([0x5a; 32].as_slice()),
        &ByteString::null(),
        &old_token,
    )?;
    let old = channel
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("old identity was not published"))?;
    assert_eq!(old.session_id(), &old_id);
    assert!(channel
        .make_channel_request_header(Duration::from_secs(1))
        .authentication_token
        .as_ref()
        .is_null());

    let new_token = SessionAuthenticationToken::new(
        &NodeId::new(2, ByteString::from(vec![0x22; 512])),
        &budget,
    )?;
    let previous_bytes = budget.used_bytes();
    let full = budget
        .reserve(budget.limit() - previous_bytes)
        .ok_or_else(|| anyhow::anyhow!("quota fill failed"))?;
    let new_id = NodeId::new(2, "second-session");

    assert!(matches!(
        channel.update_from_created_session(
            channel.begin_session_creation()?,
            &new_id,
            &ByteString::from([0x5a; 32].as_slice()),
            &ByteString::null(),
            &new_token
        ),
        Err(StatusCode::BadEncodingLimitsExceeded)
    ));
    assert!(std::ptr::eq(
        old.session_id(),
        channel
            .server_session()
            .ok_or_else(|| anyhow::anyhow!("refusal lost old identity"))?
            .session_id()
    ));
    assert_eq!(
        channel
            .make_request_header(Duration::from_secs(1))
            .authentication_token
            .as_ref(),
        old_token.as_ref()
    );
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(full);
    channel.update_from_created_session(
        channel.begin_session_creation()?,
        &new_id,
        &ByteString::from([0x5a; 32].as_slice()),
        &ByteString::null(),
        &new_token,
    )?;
    let new = channel
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("new identity was not published"))?;
    assert_eq!(new.session_id(), &new_id);
    assert_eq!(
        channel
            .make_request_header(Duration::from_secs(1))
            .authentication_token
            .as_ref(),
        new_token.as_ref()
    );
    assert!(!std::ptr::eq(old.session_id(), new.session_id()));
    assert_eq!(
        channel
            .make_session_close_header(Duration::from_secs(1), &old)
            .authentication_token
            .as_ref(),
        old_token.as_ref()
    );

    assert!(budget.used_bytes() > previous_bytes);
    channel.clear_session_if_current(&old);
    assert!(channel.server_session().is_some());
    assert_eq!(
        channel
            .make_request_header(Duration::from_secs(1))
            .authentication_token
            .as_ref(),
        new_token.as_ref()
    );
    channel.clear_session_if_current(&new);
    assert!(channel.server_session().is_none());
    assert!(channel
        .make_request_header(Duration::from_secs(1))
        .authentication_token
        .as_ref()
        .is_null());
    drop(channel);
    assert!(budget.used_bytes() > previous_bytes);
    drop(old);
    assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    drop(new);
    drop(old_token);
    drop(new_token);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn native_request_header_keeps_variable_token_admission_after_cached_identity_retirement(
) -> anyhow::Result<()> {
    let root99 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root99.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let directory = tempfile::tempdir()?;
    let client = ClientBuilder::new(directory.path(), budget.clone())
        .application_name("Request header ownership")
        .application_uri("urn:ng:request-header-ownership")
        .product_uri(CLIENT_URI)
        .client()
        .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
    let endpoint =
        DecodeScope::new(&budget).finish(EndpointDescription::from("opc.tcp://127.0.0.1:4840/"));
    let channel = client
        .session_builder()
        .connect_to_endpoint_directly(endpoint)?
        .build_channel(Arc::clone(client.certificate_store()))?;
    let id = NodeId::new(2, "header-session");
    let token = SessionAuthenticationToken::new(
        &NodeId::new(2, ByteString::from(vec![0xa5; 4096])),
        &budget,
    )?;
    channel.update_from_created_session(
        channel.begin_session_creation()?,
        &id,
        &ByteString::from([0x5a; 32].as_slice()),
        &ByteString::null(),
        &token,
    )?;
    let header = channel.make_request_header(Duration::from_secs(1));
    let cloned = header.clone();
    channel.clear_session();
    drop(channel);
    assert!(
        budget.used_bytes() >= 4096 + ByteBudget::control_bytes().expect("root layout"),
        "actual native request header token outlived all byte admission after session retirement"
    );
    assert_eq!(header.authentication_token, token);
    drop(token);
    drop(header);
    assert!(budget.used_bytes() >= 4096 + ByteBudget::control_bytes().expect("root layout"));
    drop(cloned);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[tokio::test]
async fn native_prepared_and_abandoned_queued_headers_keep_the_actual_credential_owner(
) -> anyhow::Result<()> {
    for enqueue in [false, true] {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let directory = tempfile::tempdir()?;
        let client = ClientBuilder::new(directory.path(), budget.clone())
            .application_name("Queued credential ownership")
            .application_uri("urn:ng:queued-credential-ownership")
            .product_uri(CLIENT_URI)
            .client()
            .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
        let endpoint = DecodeScope::new(&budget)
            .finish(EndpointDescription::from("opc.tcp://127.0.0.1:4840/"));
        let channel = client
            .session_builder()
            .connect_to_endpoint_directly(endpoint)?
            .build_channel(Arc::clone(client.certificate_store()))?;
        channel.secure_channel.write().install_security_token(
            opcua_types::ChannelSecurityToken {
                channel_id: 1,
                token_id: 1,
                created_at: opcua_types::DateTime::now(),
                revised_lifetime: 60000,
            },
            &ByteString::null(),
        )?;
        let (send, mut receive) = crate::transport::admission::RequestSend::new(
            crate::transport::admission::RequestSend::DEFAULT_SERVICE_LIMIT,
            crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
            Arc::clone(&channel.encoding_context),
        )?;
        drop(channel.request_send.write().replace(send));
        let baseline = budget.used_bytes();
        let token = SessionAuthenticationToken::new(
            &NodeId::new(2, ByteString::from(vec![0x5a; 4096])),
            &budget,
        )?;
        let prepared = Write::new_manual(0, Duration::from_secs(1), token.clone(), 7)
            .node(WriteValue::value_attr(
                NodeId::new(2, 1u32),
                Variant::Int32(42),
            ))
            .prepare(&channel)
            .await?;
        drop(token);
        channel.clear_session();
        assert!(budget.used_bytes() >= baseline + 4096);
        if enqueue {
            assert!(prepared.send().now_or_never().is_none());
            assert!(budget.used_bytes() >= baseline + 4096,
                "abandoned native observer released credential bytes still retained by the real queue");
            let outgoing = receive.try_recv()?;
            let context = channel.encoding_context.read();
            let scope = DecodeScope::new(&budget);
            let base = context.context();
            let ctx = base.with_decode_scope(&scope);
            let decoded = RequestMessage::decode_by_object_id(
                &mut Cursor::new(outgoing.request.as_ref()),
                outgoing.request.type_id().as_object_id()?,
                &ctx,
            )?;
            let decoded = scope.finish(decoded);
            assert_eq!(
                decoded.request_header().authentication_token.as_ref(),
                &NodeId::new(2, ByteString::from(vec![0x5a; 4096]))
            );
            drop(decoded);
            drop(context);
            drop(outgoing);
        } else {
            drop(prepared);
            assert!(receive.try_recv().is_err());
        }
        assert_eq!(budget.used_bytes(), baseline);
        drop(channel);
        drop(receive);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

#[tokio::test]
async fn native_prepare_refuses_a_foreign_variable_credential_domain_before_queueing(
) -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let foreign = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let directory = tempfile::tempdir()?;
    let client = ClientBuilder::new(directory.path(), budget.clone())
        .application_name("Credential domain refusal")
        .application_uri("urn:ng:credential-domain-refusal")
        .product_uri(CLIENT_URI)
        .client()
        .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
    let endpoint =
        DecodeScope::new(&budget).finish(EndpointDescription::from("opc.tcp://127.0.0.1:4840/"));
    let channel = client
        .session_builder()
        .connect_to_endpoint_directly(endpoint)?
        .build_channel(Arc::clone(client.certificate_store()))?;
    let (send, mut receive) = crate::transport::admission::RequestSend::new(
        crate::transport::admission::RequestSend::DEFAULT_SERVICE_LIMIT,
        crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
        Arc::clone(&channel.encoding_context),
    )?;
    drop(channel.request_send.write().replace(send));
    let baseline = budget.used_bytes();
    let token = SessionAuthenticationToken::new(
        &NodeId::new(2, ByteString::from(vec![0x5a; 4096])),
        &foreign,
    )?;
    let result = Write::new_manual(0, Duration::from_secs(1), token.clone(), 7)
        .node(WriteValue::value_attr(
            NodeId::new(2, 1u32),
            Variant::Int32(42),
        ))
        .prepare(&channel)
        .await;
    assert!(matches!(result, Err(ref error) if error.status() == StatusCode::BadInvalidArgument));
    assert!(receive.try_recv().is_err());
    assert_eq!(budget.used_bytes(), baseline);
    drop(token);
    assert_eq!(
        foreign.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    drop(channel);
    drop(receive);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Install a real native sender while keeping transport polling under test control.
fn payload_test_channel(
    budget: &ByteBudget,
) -> anyhow::Result<(
    super::AsyncSecureChannel,
    crate::transport::admission::RequestRecv,
    tempfile::TempDir,
)> {
    let directory = tempfile::tempdir()?;
    let client = ClientBuilder::new(directory.path(), budget.clone())
        .application_name("Prepared request payload ownership")
        .application_uri("urn:ng:prepared-payload-ownership")
        .product_uri(CLIENT_URI)
        .client()
        .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
    let endpoint =
        DecodeScope::new(budget).finish(EndpointDescription::from("opc.tcp://127.0.0.1:4840/"));
    let channel = client
        .session_builder()
        .connect_to_endpoint_directly(endpoint)?
        .build_channel(Arc::clone(client.certificate_store()))?;
    let (send, receive) = crate::transport::admission::RequestSend::new(
        crate::transport::admission::RequestSend::DEFAULT_SERVICE_LIMIT,
        crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
        Arc::clone(&channel.encoding_context),
    )?;
    drop(channel.request_send.write().replace(send));
    Ok((channel, receive, directory))
}

#[tokio::test]
async fn native_request_payload_zero_quota_refuses_before_prepared_retention() -> anyhow::Result<()>
{
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let (channel, mut receive, _directory) = payload_test_channel(&budget)?;
    let baseline = budget.used_bytes();
    let admission_bytes = {
        let sender = channel.request_send.read();
        let sender = sender
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing native sender"))?;
        let admission = sender.admit(&opcua_types::ReadRequest::default().into())?;
        let bytes = budget.used_bytes() - baseline;
        drop(admission);
        bytes
    };
    let fill = budget
        .reserve(budget.limit() - baseline - admission_bytes)
        .ok_or_else(|| anyhow::anyhow!("fill all bytes except exact native admission metadata"))?;

    let result = Write::new_manual(0, Duration::from_secs(1), Default::default(), 7)
        .node(WriteValue::value_attr(
            NodeId::new(2, 1u32),
            Variant::ByteString(ByteString::from(vec![0xa5; 8192])),
        ))
        .prepare(&channel)
        .await;
    assert!(
        matches!(result, Err(ref error) if error.status() == StatusCode::BadEncodingLimitsExceeded),
        "native preparation retained a general Write payload with zero aggregate bytes"
    );
    assert!(receive.try_recv().is_err());
    assert_eq!(budget.used_bytes(), budget.limit() - admission_bytes);
    drop(fill);
    assert_eq!(budget.used_bytes(), baseline);
    drop(channel);
    drop(receive);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[tokio::test]
async fn native_request_payload_prepared_and_abandoned_queue_keep_actual_bytes(
) -> anyhow::Result<()> {
    for enqueue in [false, true] {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let (channel, mut receive, _directory) = payload_test_channel(&budget)?;
        // The baseline includes an independently retained endpoint; keep that actual owner live.
        let endpoint = channel.endpoint_info().endpoint.clone();
        let baseline = budget.used_bytes();
        let prepared = Write::new_manual(0, Duration::from_secs(1), Default::default(), 7)
            .node(WriteValue::value_attr(
                NodeId::new(2, 1u32),
                Variant::ByteString(ByteString::from(vec![0xa5; 8192])),
            ))
            .prepare(&channel)
            .await?;
        assert!(
            budget.used_bytes() >= baseline + 8192,
            "prepared native payload outlived aggregate byte admission"
        );
        if enqueue {
            assert!(prepared.send().now_or_never().is_none());
            assert!(
                budget.used_bytes() >= baseline + 8192,
                "cancelled observer returned credit while the real outgoing queue retained payload"
            );
            let outgoing = receive.try_recv()?;
            drop(channel);
            assert!(budget.used_bytes() >= baseline + 8192);
            drop(outgoing);
        } else {
            drop(channel);
            assert!(budget.used_bytes() >= baseline + 8192);
            drop(prepared);
            assert!(receive.try_recv().is_err());
        }
        assert_eq!(budget.used_bytes(), baseline);
        drop(receive);
        drop(endpoint);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

#[tokio::test]
async fn native_request_payload_full_shared_domain_refuses_another_association_then_recovers(
) -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let (first, _receive, _first_directory) = payload_test_channel(&budget)?;
    let (second, mut receive, _second_directory) = payload_test_channel(&budget)?;
    let baseline = budget.used_bytes();
    let held = Write::new_manual(0, Duration::from_secs(1), Default::default(), 7)
        .node(WriteValue::value_attr(
            NodeId::new(2, 1u32),
            Variant::ByteString(ByteString::from(vec![0xa5; 8192])),
        ))
        .prepare(&first)
        .await?;
    let retained = budget.used_bytes();
    assert!(retained >= baseline + 8192);
    let full = budget
        .reserve(budget.limit() - retained)
        .ok_or_else(|| anyhow::anyhow!("fill payload quota"))?;
    let result = Write::new_manual(0, Duration::from_secs(1), Default::default(), 8)
        .node(WriteValue::value_attr(
            NodeId::new(2, 1u32),
            Variant::Int32(42),
        ))
        .prepare(&second)
        .await;
    assert!(
        matches!(result, Err(ref error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
    );
    assert!(receive.try_recv().is_err());
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(full);
    assert_eq!(budget.used_bytes(), retained);
    drop(held);
    assert_eq!(budget.used_bytes(), baseline);
    let recovered = Write::new_manual(0, Duration::from_secs(1), Default::default(), 9)
        .node(WriteValue::value_attr(
            NodeId::new(2, 1u32),
            Variant::Int32(43),
        ))
        .prepare(&second)
        .await?;
    assert!(budget.used_bytes() > baseline);
    drop(recovered);
    assert_eq!(budget.used_bytes(), baseline);
    drop(first);
    drop(second);
    drop(_receive);
    drop(receive);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Namespace publication is fenced by actual native identity, deadline and original allocation domain.
#[test]
fn native_namespace_cache_channel_publication_fences_replaced_identity_and_deadline(
) -> anyhow::Result<()> {
    let root100 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root100.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let (channel, receive, _directory) = payload_test_channel(&budget)?;
    let first_token = SessionAuthenticationToken::from(11u32);
    channel.update_from_created_session(
        channel.begin_session_creation()?,
        &NodeId::new(1, 11u32),
        &ByteString::from([0x5a; 32].as_slice()),
        &ByteString::null(),
        &first_token,
    )?;
    let first = channel
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("missing first identity"))?;
    let first_map = opcua_types::namespaces::NamespaceMap::from_uris(
        &["http://opcfoundation.org/UA/".into(), "urn:first".into()],
        &budget,
    )?;
    let observer = first_map.clone();
    channel.install_namespaces(&first, first_map, Instant::now() + Duration::from_secs(2))?;
    assert_eq!(
        channel
            .encoding_context
            .read()
            .namespaces()
            .get_index("urn:first"),
        Some(1)
    );
    channel.update_from_created_session(
        channel.begin_session_creation()?,
        &NodeId::new(1, 22u32),
        &ByteString::from([0x5a; 32].as_slice()),
        &ByteString::null(),
        &SessionAuthenticationToken::from(22u32),
    )?;
    let second = channel
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("missing second identity"))?;
    assert_eq!(
        channel
            .encoding_context
            .read()
            .namespaces()
            .get_index("urn:first"),
        None
    );
    assert_eq!(observer.get_index("urn:first"), Some(1));
    let new_map = opcua_types::namespaces::NamespaceMap::from_uris(
        &["http://opcfoundation.org/UA/".into(), "urn:second".into()],
        &budget,
    )?;
    assert!(
        matches!(channel.install_namespaces(&first, new_map.clone(), Instant::now() + Duration::from_secs(2)), Err(error) if error.status() == StatusCode::BadSessionIdInvalid)
    );
    assert!(
        matches!(channel.install_namespaces(&second, new_map.clone(), Instant::now()), Err(error) if error.status() == StatusCode::BadTimeout)
    );
    assert_eq!(
        channel
            .encoding_context
            .read()
            .namespaces()
            .get_index("urn:second"),
        None
    );
    channel.install_namespaces(&second, new_map, Instant::now() + Duration::from_secs(2))?;
    assert_eq!(
        channel
            .encoding_context
            .read()
            .namespaces()
            .get_index("urn:second"),
        Some(1)
    );
    channel.clear_session();
    assert!(
        matches!(channel.install_namespaces(&second, observer.clone(), Instant::now() + Duration::from_secs(2)), Err(error) if error.status() == StatusCode::BadSessionIdInvalid)
    );
    drop(first);
    drop(second);
    drop(channel);
    drop(receive);
    assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    drop(observer);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Exact deadline equality is expired even if the platform clock returns the same tick twice.
#[test]
fn native_browse_cache_header_rejects_exact_deadline() -> anyhow::Result<()> {
    let root101 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root101.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let (channel, receive, _directory) = payload_test_channel(&budget)?;
    channel.update_from_created_session(
        channel.begin_session_creation()?,
        &NodeId::from(11u32),
        &ByteString::from([0x5a; 32].as_slice()),
        &ByteString::null(),
        &SessionAuthenticationToken::from(11u32),
    )?;
    let identity = channel
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("missing fixture identity"))?;
    let deadline = Instant::now();
    for now in [deadline, deadline + Duration::from_nanos(1)] {
        assert!(
            matches!(
                channel.make_session_header_with_clock(&identity, deadline, || now),
                Err(StatusCode::BadTimeout)
            ),
            "zero or elapsed remaining time constructed a live header"
        );
    }
    drop(identity);
    drop(channel);
    drop(receive);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Model publication replaces one acquired loader while surviving values retain their own admission.
#[test]
fn native_type_acquisition_installation_tracks_original_session_and_last_value(
) -> anyhow::Result<()> {
    use opcua_types::custom::{
        DynamicStructure, EncodingIds, ParentIds, TypeInfo, TypeTreeBuilder,
    };

    let root102 = ByteBudget::control_bytes().expect("test root layout");

    let budget = ByteBudget::try_new(root102.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let (channel, receive, _directory) = payload_test_channel(&budget)?;
    channel.update_from_created_session(
        channel.begin_session_creation()?,
        &NodeId::new(1, 11u32),
        &ByteString::from([0x5a; 32].as_slice()),
        &ByteString::null(),
        &SessionAuthenticationToken::from(11u32),
    )?;
    let identity = channel
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("Missing identity"))?;
    let namespaces = opcua_types::namespaces::NamespaceMap::from_uris(
        &["http://opcfoundation.org/UA/".into(), "urn:model".into()],
        &budget,
    )?;
    let token = tokio_util::sync::CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    channel.install_namespaces(&identity, namespaces.clone(), deadline)?;
    let id = NodeId::new(1, "schema".repeat(4000));
    let parents = ParentIds::new(&budget).add_type(&id, &DataTypeId::Structure.into())?;
    let definition = opcua_types::extension_object::ExtensionObject::build(
        DecodeScope::new(&budget),
        |scope| {
            let mut fields = scope.vector::<opcua_types::StructureField>(1)?;
            scope.reserve_array::<u8>(5)?;
            fields.push(opcua_types::StructureField {
                name: "Value".into(),
                data_type: DataTypeId::Int32.into(),
                value_rank: -1,
                ..Default::default()
            });
            Ok(opcua_types::StructureDefinition {
                default_encoding_id: NodeId::new(1, 6002u32),
                base_data_type: DataTypeId::Structure.into(),
                structure_type: opcua_types::StructureType::Structure,
                fields: Some(fields),
            })
        },
    )?;
    let definition = opcua_types::extension_object::body::ExtensionBody::<
        opcua_types::StructureDefinition,
    >::try_from(definition)
    .map_err(|_| anyhow::anyhow!("Fixture definition has wrong body type"))?;
    let name = Decoded::<opcua_types::UAString>::try_from(("Schema", DecodeScope::new(&budget)))?
        .map(String::from);
    let encodings = DecodeScope::new(&budget).finish(EncodingIds {
        binary_id: NodeId::new(1, 6002u32),
        ..Default::default()
    });
    let info = TypeInfo::Struct(opcua_types::custom::StructTypeInfo::from_definition(
        definition, name, encodings, false, &id, &parents,
    )?);
    let tree = TypeTreeBuilder::new(parents)
        .add_type(&id, info)?
        .finish()?;
    let info = tree
        .get_struct_type(&id)
        .ok_or_else(|| anyhow::anyhow!("Missing structure"))?
        .clone();
    let scope = DecodeScope::new(&budget);
    let mut values = scope.vector::<Variant>(1)?;
    values.push(Variant::Int32(7));
    let value = scope.finish(DynamicStructure::new_struct(info, tree.clone(), values)?);
    let base_loaders = channel
        .encoding_context
        .write()
        .loaders_mut()
        .iter()
        .count();
    channel.install_type_model(&identity, &namespaces, tree.clone(), deadline, &token)?;
    channel.install_type_model(&identity, &namespaces, tree.clone(), deadline, &token)?;
    assert_eq!(
        channel
            .encoding_context
            .write()
            .loaders_mut()
            .iter()
            .count(),
        base_loaders + 1
    );
    assert_eq!(
        channel.install_type_model(&identity, &namespaces, tree.clone(), Instant::now(), &token),
        Err(StatusCode::BadTimeout)
    );
    channel.update_from_created_session(
        channel.begin_session_creation()?,
        &NodeId::new(1, 22u32),
        &ByteString::from([0x5a; 32].as_slice()),
        &ByteString::null(),
        &SessionAuthenticationToken::from(22u32),
    )?;
    assert_eq!(
        channel
            .encoding_context
            .write()
            .loaders_mut()
            .iter()
            .count(),
        base_loaders
    );
    assert_eq!(
        channel.install_type_model(&identity, &namespaces, tree.clone(), deadline, &token),
        Err(StatusCode::BadSessionIdInvalid)
    );
    assert_eq!(
        channel.ensure_model_until(&identity, Some(&namespaces), deadline),
        Err(StatusCode::BadSessionIdInvalid)
    );
    drop(tree);
    drop(identity);
    drop(namespaces);
    drop(channel);
    drop(receive);
    assert_eq!(value.values(), [Variant::Int32(7)]);
    assert!(
        budget.used_bytes() >= 20_000 + ByteBudget::control_bytes().expect("root layout"),
        "A surviving value detached its schema admission"
    );
    drop(value);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// A concurrent namespace remap retires installed schemas and rejects the old acquisition origin.
#[test]
fn native_type_acquisition_namespace_meaning_is_fenced() -> anyhow::Result<()> {
    use opcua_types::{
        custom::{ParentIds, TypeTreeBuilder},
        namespaces::NamespaceMap,
    };

    let root103 = ByteBudget::control_bytes().expect("test root layout");

    let budget = ByteBudget::try_new(root103.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let (channel, receive, _directory) = payload_test_channel(&budget)?;
    channel.update_from_created_session(
        channel.begin_session_creation()?,
        &NodeId::new(1, 11u32),
        &ByteString::from([0x5a; 32].as_slice()),
        &ByteString::null(),
        &SessionAuthenticationToken::from(11u32),
    )?;
    let identity = channel
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("Missing identity"))?;
    let original = NamespaceMap::from_uris(
        &["http://opcfoundation.org/UA/".into(), "urn:first".into()],
        &budget,
    )?;
    let extended = NamespaceMap::from_uris(
        &[
            "http://opcfoundation.org/UA/".into(),
            "urn:first".into(),
            "urn:second".into(),
        ],
        &budget,
    )?;
    let remapped = NamespaceMap::from_uris(
        &[
            "http://opcfoundation.org/UA/".into(),
            "urn:second".into(),
            "urn:first".into(),
        ],
        &budget,
    )?;
    let tree = TypeTreeBuilder::new(ParentIds::new(&budget)).finish()?;
    let token = tokio_util::sync::CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    channel.install_namespaces(&identity, original.clone(), deadline)?;
    let base_loaders = channel
        .encoding_context
        .write()
        .loaders_mut()
        .iter()
        .count();
    channel.install_type_model(&identity, &original, tree.clone(), deadline, &token)?;
    channel.install_namespaces(&identity, extended, deadline)?;
    assert_eq!(
        channel
            .encoding_context
            .write()
            .loaders_mut()
            .iter()
            .count(),
        base_loaders + 1
    );
    channel.ensure_model_until(&identity, Some(&original), deadline)?;
    channel.install_namespaces(&identity, remapped, deadline)?;
    assert_eq!(
        channel
            .encoding_context
            .write()
            .loaders_mut()
            .iter()
            .count(),
        base_loaders
    );
    assert_eq!(
        channel.ensure_model_until(&identity, Some(&original), deadline),
        Err(StatusCode::BadNodeIdInvalid)
    );
    assert_eq!(
        channel.install_type_model(&identity, &original, tree, deadline, &token),
        Err(StatusCode::BadNodeIdInvalid)
    );
    assert_eq!(
        channel.ensure_model_until(&identity, None, Instant::now()),
        Err(StatusCode::BadTimeout)
    );
    drop(original);
    drop(identity);
    drop(channel);
    drop(receive);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Finite positive remaining time never becomes the protocol's no-timeout sentinel.
#[test]
fn native_browse_cache_positive_submillisecond_header_is_finite() -> anyhow::Result<()> {
    let root104 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root104.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let (channel, receive, _directory) = payload_test_channel(&budget)?;
    channel.update_from_created_session(
        channel.begin_session_creation()?,
        &NodeId::from(11u32),
        &ByteString::from([0x5a; 32].as_slice()),
        &ByteString::null(),
        &SessionAuthenticationToken::from(11u32),
    )?;
    let identity = channel
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("missing fixture identity"))?;
    let now = Instant::now();
    for (remaining, expected_hint) in [
        (Duration::from_nanos(1), 1),
        (Duration::from_millis(1), 1),
        (Duration::from_nanos(1_000_001), 2),
        (Duration::from_millis(u64::from(u32::MAX) + 1), u32::MAX),
    ] {
        let header = channel.make_session_header_with_clock(&identity, now + remaining, || now)?;
        assert_eq!(
            header.timeout_hint, expected_hint,
            "finite monotonic remaining time lost its bounded millisecond hint"
        );
    }
    drop(identity);
    drop(channel);
    drop(receive);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Exercise the actual request queue and signed reply before publishing a server session.
/// The controlled reply seam is separate from the independent secure TCP peer gates.
#[tokio::test]
async fn create_session_requires_the_original_channel_certificate_before_publishing_identity(
) -> anyhow::Result<()> {
    let _certificate_cpu = crate::CERTIFICATE_PEER_TEST_CPU.lock().await;
    for replace_certificate in [false, true] {
        let directory = tempfile::tempdir()?;
        let (first_store, first) = certificate(
            &directory.path().join("first"),
            SERVER_URI,
            ApplicationType::Server,
        )?;
        let (second_store, second) = certificate(
            &directory.path().join("second"),
            SERVER_URI,
            ApplicationType::Server,
        )?;
        assert_ne!(first.as_der(), second.as_der());
        let (signing_store, signing_certificate) = if replace_certificate {
            (&second_store, &second)
        } else {
            (&first_store, &first)
        };
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let client = ClientBuilder::new(directory.path().join("client"), budget.clone())
            .application_name("Original channel certificate binding")
            .application_uri(CLIENT_URI)
            .product_uri(CLIENT_URI)
            .create_sample_keypair(true)
            .trust_server_certs(true)
            .verify_server_certs(true)
            .client()
            .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
        let mut endpoint = EndpointDescription::from((
            "opc.tcp://127.0.0.1:4840/",
            SecurityPolicy::Basic256Sha256.to_str(),
            MessageSecurityMode::SignAndEncrypt,
            UserTokenPolicy::anonymous(),
        ));
        endpoint.server.application_uri = SERVER_URI.into();
        endpoint.server_certificate = ByteString::from(first.as_der());
        let endpoint = Decoded::cloned(&endpoint, DecodeScope::new(&budget))?;
        let channel = client
            .session_builder()
            .connect_to_endpoint_directly(endpoint)?
            .build_channel(Arc::clone(client.certificate_store()))?;
        {
            let mut secure = channel.secure_channel.write();
            secure.set_security_policy(SecurityPolicy::Basic256Sha256);
            secure.set_security_mode(MessageSecurityMode::SignAndEncrypt);
            secure.set_remote_cert_from_byte_string(&ByteString::from(first.as_der()))?;
            secure.set_local_nonce(&[0x44; 32])?;
            secure.install_security_token(
                opcua_types::ChannelSecurityToken {
                    channel_id: 1,
                    token_id: 1,
                    created_at: opcua_types::DateTime::now(),
                    revised_lifetime: 60000,
                },
                &ByteString::from([0x55; 32].as_slice()),
            )?;
        }
        let (send, mut receive) = crate::transport::admission::RequestSend::new(
            crate::transport::admission::RequestSend::DEFAULT_SERVICE_LIMIT,
            crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
            Arc::clone(&channel.encoding_context),
        )?;
        drop(channel.request_send.write().replace(send));
        let own_certificate = channel
            .read_own_certificate()
            .ok_or_else(|| anyhow::anyhow!("missing client certificate"))?;
        let operation = crate::services::CreateSession::new_manual(
            channel.certificate_store(),
            &channel.endpoint_info().endpoint,
            1,
            Duration::from_secs(3),
            7,
        )
        .client_certificate(own_certificate.clone())
        .client_description(ApplicationDescription {
            application_uri: CLIENT_URI.into(),
            application_type: ApplicationType::Client,
            ..Default::default()
        })
        .endpoint_url("opc.tcp://127.0.0.1:4840/")
        .session_timeout(60000.0)
        .send(&channel);
        let reply = async {
            let outgoing = receive
                .recv()
                .await
                .ok_or_else(|| anyhow::anyhow!("CreateSession was not queued"))?;
            let request = {
                let context = channel.encoding_context().read();
                let scope = DecodeScope::new(&budget);
                let base = context.context();
                let scoped = base.with_decode_scope(&scope);
                let mut cursor = Cursor::new(outgoing.request.as_ref());
                let request =
                    <opcua_types::CreateSessionRequest as opcua_types::BinaryDecodable>::decode(
                        &mut cursor,
                        &scoped,
                    )?;
                assert_eq!(cursor.position() as usize, outgoing.request.as_ref().len());
                scope.finish(request)
            };
            let signing_key = signing_store.read_own_private_key()?;
            let scope = DecodeScope::new(&budget);
            let signature = scope.adopt(opcua_crypto::create_signature_data(
                &signing_key,
                scope.child()?,
                SecurityPolicy::Basic256Sha256,
                request.client_certificate.as_ref(),
                request.client_nonce.as_ref(),
            )?)?;
            // Both responses carry a cryptographically valid signature over the actual original nonce.
            opcua_crypto::verify_signature_data(
                &signature,
                DecodeScope::new(&budget),
                SecurityPolicy::Basic256Sha256,
                signing_certificate,
                &own_certificate,
                request.client_nonce.as_ref(),
            )?;
            let response: ResponseMessage = CreateSessionResponse {
                response_header: opcua_types::ResponseHeader {
                    request_handle: request.request_header.request_handle,
                    ..Default::default()
                },
                session_id: NodeId::new(2, 123u32),
                authentication_token: SessionAuthenticationToken::new(
                    &NodeId::new(2, 456u32),
                    &budget,
                )?,
                server_nonce: ByteString::from([0x66; 32].as_slice()),
                server_certificate: ByteString::from(signing_certificate.as_der()),
                server_signature: signature,
                revised_session_timeout: 60000.0,
                ..Default::default()
            }
            .into();
            let response = scope.finish(response);
            let chunks = {
                let secure = channel.secure_channel.read();
                Chunker::encode(
                    SequenceNumberHandle::new(false),
                    1,
                    0,
                    0,
                    0,
                    &secure,
                    response.as_ref(),
                )?
            };
            let decoded = {
                let secure = channel.secure_channel.read();
                Chunker::decode::<ResponseMessage>(chunks.iter(), &secure, None)?
            };
            outgoing
                .callback
                .ok_or_else(|| anyhow::anyhow!("CreateSession reply owner missing"))?
                .complete(Ok(decoded));
            Ok::<_, anyhow::Error>(())
        };
        let (result, replied) = tokio::join!(operation, reply);
        replied?;
        if replace_certificate {
            assert!(
                matches!(result,Err(error) if error.status()==StatusCode::BadCertificateInvalid)
            );
            assert!(
                channel.server_session().is_none(),
                "a different valid certificate published a session identity"
            );
            let name = CertificateStore::cert_file_name(&second)?;
            assert!(
                !channel
                    .certificate_store()
                    .read()
                    .trusted_certs_dir()
                    .join(name.as_str())
                    .exists(),
                "mismatched channel certificate reached trust-store publication"
            );
        } else {
            drop(result?);
            assert!(channel.server_session().is_some());
        }
        assert_eq!(
            ByteString::from(
                channel
                    .secure_channel
                    .read()
                    .remote_cert()
                    .ok_or_else(|| anyhow::anyhow!("Missing retained remote certificate"))?
                    .as_der()
            ),
            ByteString::from(first.as_der())
        );
        drop(own_certificate);
        drop(receive);
        drop(channel);
        drop(client);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout"),
            "certificate reply/session work retained original client credit"
        );
    }
    Ok(())
}

/// A cancelled real Publish observer leaves its admitted ACK pending for a later native request.
#[tokio::test]
async fn cancelled_real_publish_keeps_original_ack_until_a_definite_correlated_reply(
) -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(16 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let directory = tempfile::tempdir()?;
    let client = ClientBuilder::new(directory.path(), budget.clone())
        .application_name("Admitted Publish cancellation")
        .application_uri("urn:ng:publish-cancel-owner")
        .product_uri(CLIENT_URI)
        .client()
        .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
    let endpoint = client.anonymous_session_endpoint("opc.tcp://127.0.0.1:4840/")?;
    let (session, event_loop) = client
        .session_builder()
        .connect_to_endpoint_directly(endpoint)?
        .build(Arc::clone(client.certificate_store()))?;
    drop(event_loop);
    let channel = session.channel();
    channel.secure_channel.write().install_security_token(
        opcua_types::ChannelSecurityToken {
            channel_id: 1,
            token_id: 1,
            created_at: opcua_types::DateTime::now(),
            revised_lifetime: 60000,
        },
        &ByteString::null(),
    )?;
    let token = SessionAuthenticationToken::new(&NodeId::new(2, 123u32), &budget)?;
    channel.update_from_created_session(
        channel.begin_session_creation()?,
        &NodeId::new(2, 456u32),
        &ByteString::from([0x66; 32].as_slice()),
        &ByteString::null(),
        &token,
    )?;
    drop(token);
    let (send, mut receive) = crate::transport::admission::RequestSend::new(
        crate::transport::admission::RequestSend::DEFAULT_SERVICE_LIMIT,
        crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
        Arc::clone(&channel.encoding_context),
    )?;
    drop(channel.request_send.write().replace(send));
    session
        .subscription_state
        .lock()
        .acknowledgements
        .insert(7, 41)?;
    let baseline = budget.used_bytes();
    let mut cancelled = Box::pin(session.publish());
    assert!(cancelled.as_mut().now_or_never().is_none());
    let abandoned = receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("Publish was not queued"))?;
    drop(cancelled);
    assert!(abandoned
        .callback
        .as_ref()
        .is_some_and(|callback| callback.is_closed()));
    assert_eq!(
        session
            .subscription_state
            .lock()
            .acknowledgements
            .snapshot()?
            .request_values()?
            .len(),
        1
    );
    assert!(
        budget.used_bytes() > baseline,
        "native queued Publish released its real payload too early"
    );
    drop(abandoned);
    assert_eq!(budget.used_bytes(), baseline);

    let mut retry = Box::pin(session.publish());
    assert!(retry.as_mut().now_or_never().is_none());
    let outgoing = receive
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("retry Publish was not queued"))?;
    let request = {
        let context = channel.encoding_context().read();
        let scope = DecodeScope::new(&budget);
        let base = context.context();
        let scoped = base.with_decode_scope(&scope);
        let mut cursor = Cursor::new(outgoing.request.as_ref());
        let value = <opcua_types::PublishRequest as opcua_types::BinaryDecodable>::decode(
            &mut cursor,
            &scoped,
        )?;
        assert_eq!(cursor.position() as usize, outgoing.request.as_ref().len());
        scope.finish(value)
    };
    let acks = request
        .subscription_acknowledgements
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("original ACK was lost"))?;
    assert_eq!(acks.len(), 1);
    assert_eq!((acks[0].subscription_id, acks[0].sequence_number), (7, 41));
    let response: ResponseMessage = opcua_types::PublishResponse {
        response_header: opcua_types::ResponseHeader {
            request_handle: request.request_header.request_handle,
            ..Default::default()
        },
        subscription_id: 7,
        results: Some(vec![StatusCode::Good]),
        notification_message: opcua_types::NotificationMessage {
            sequence_number: 42,
            ..Default::default()
        },
        ..Default::default()
    }
    .into();
    let chunks = {
        let secure = channel.secure_channel.read();
        Chunker::encode(
            SequenceNumberHandle::new(true),
            1,
            0,
            0,
            0,
            &secure,
            &response,
        )?
    };
    let decoded = {
        let secure = channel.secure_channel.read();
        Chunker::decode::<ResponseMessage>(chunks.iter(), &secure, None)?
    };
    outgoing
        .callback
        .ok_or_else(|| anyhow::anyhow!("retry reply owner missing"))?
        .complete(Ok(decoded));
    drop(outgoing.request);
    drop(outgoing.admission);
    assert!(!retry.await?);
    assert!(session
        .subscription_state
        .lock()
        .acknowledgements
        .snapshot()?
        .request_values()?
        .is_empty());
    drop(request);
    drop(chunks);
    drop(response);
    drop(receive);
    drop(session);
    drop(client);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Actual ModifySubscription replies retain fractional timing and refuse malformed peer revisions atomically.
#[tokio::test]
async fn actual_modify_subscription_keeps_exact_revision_and_invalid_reply_preserves_cache(
) -> anyhow::Result<()> {
    for (revised, revised_lifetime, revised_keepalive, valid) in [
        (0.125, 600, 5, true),
        (f64::NAN, 600, 5, false),
        (f64::INFINITY, 600, 5, false),
        (0.0, 600, 5, false),
        (-1.0, 600, 5, false),
        (f64::MAX, 600, 5, false),
        (f64::MIN_POSITIVE, 600, 5, false),
        (1.0, 0, 5, false),
        (1.0, 600, 0, false),
        (1.0, 2, 5, false),
    ] {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let directory = tempfile::tempdir()?;
        let client = ClientBuilder::new(directory.path(), budget.clone())
            .application_name("Exact revised subscription timing")
            .application_uri("urn:ng:revised-subscription")
            .product_uri(CLIENT_URI)
            .client()
            .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
        let endpoint = client.anonymous_session_endpoint("opc.tcp://127.0.0.1:4840/")?;
        let (session, event_loop) = client
            .session_builder()
            .connect_to_endpoint_directly(endpoint)?
            .build(Arc::clone(client.certificate_store()))?;
        drop(event_loop);
        let channel = session.channel();
        channel.secure_channel.write().install_security_token(
            opcua_types::ChannelSecurityToken {
                channel_id: 1,
                token_id: 1,
                created_at: opcua_types::DateTime::now(),
                revised_lifetime: 60000,
            },
            &ByteString::null(),
        )?;
        let token = SessionAuthenticationToken::new(&NodeId::new(2, 123u32), &budget)?;
        channel.update_from_created_session(
            channel.begin_session_creation()?,
            &NodeId::new(2, 456u32),
            &ByteString::from([0x66; 32].as_slice()),
            &ByteString::null(),
            &token,
        )?;
        drop(token);
        session.install_subscription(crate::Subscription::new(
            7,
            Duration::from_millis(1),
            300,
            3,
            10,
            0,
            true,
            {
                let callback_budget = session
                    .encoding_context()
                    .read()
                    .allocation_budget()
                    .clone();
                crate::callback::SubscriptionCallback::build(
                    DecodeScope::new(&callback_budget),
                    |scope| SubscriptionCallbacks::new(scope, |_| {}, |_, _| {}, |_, _| {}),
                )?
            },
        ))?;
        let (send, mut receive) = crate::transport::admission::RequestSend::new(
            crate::transport::admission::RequestSend::DEFAULT_SERVICE_LIMIT,
            crate::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
            Arc::clone(&channel.encoding_context),
        )?;
        drop(channel.request_send.write().replace(send));
        let mut operation =
            Box::pin(session.modify_subscription(7, Duration::from_millis(2), 600, 5, 20, 1));
        assert!(operation.as_mut().now_or_never().is_none());
        let outgoing = receive
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("ModifySubscription was not queued"))?;
        let response: ResponseMessage = opcua_types::ModifySubscriptionResponse {
            response_header: opcua_types::ResponseHeader {
                request_handle: outgoing.request.request_handle(),
                ..Default::default()
            },
            revised_publishing_interval: revised,
            revised_lifetime_count: revised_lifetime,
            revised_max_keep_alive_count: revised_keepalive,
        }
        .into();
        let chunks = {
            let secure = channel.secure_channel.read();
            Chunker::encode(
                SequenceNumberHandle::new(true),
                1,
                0,
                0,
                0,
                &secure,
                &response,
            )?
        };
        let decoded = {
            let secure = channel.secure_channel.read();
            Chunker::decode::<ResponseMessage>(chunks.iter(), &secure, None)?
        };
        outgoing
            .callback
            .ok_or_else(|| anyhow::anyhow!("ModifySubscription reply owner missing"))?
            .complete(Ok(decoded));
        drop(outgoing.request);
        drop(outgoing.admission);
        let result = operation.await;
        {
            let state = session.subscription_state.lock();
            let subscription = state
                .get(7)
                .ok_or_else(|| anyhow::anyhow!("cache disappeared"))?;
            if valid {
                result?;
                assert_eq!(
                    subscription.publishing_interval(),
                    Duration::from_micros(125),
                    "the actual revised publishing interval was truncated"
                );
                assert_eq!(subscription.lifetime_count(), 600);
                assert_eq!(subscription.max_keep_alive_count(), 5);
                assert_eq!(subscription.max_notifications_per_publish(), 20);
                assert_eq!(subscription.priority(), 1);
            } else {
                assert!(
                    matches!(result,Err(error)if error.status()==StatusCode::BadUnexpectedError)
                );
                assert_eq!(subscription.publishing_interval(), Duration::from_millis(1));
                assert_eq!(subscription.lifetime_count(), 300);
                assert_eq!(subscription.max_keep_alive_count(), 3);
                assert_eq!(subscription.max_notifications_per_publish(), 10);
                assert_eq!(subscription.priority(), 0);
            }
        }
        drop(response);
        drop(chunks);
        drop(receive);
        drop(session);
        drop(client);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}
