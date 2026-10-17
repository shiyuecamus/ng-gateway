//! Native deadline regressions against a real TCP OPC UA reference server.
//! Built-in peers share async-opcua-core. The explicitly ignored C peer test
//! uses fixed open62541 separately; none of these tests claim certification.

use crate::{
    services::{write::Write, CreateMonitoredItems, CreateSubscription, Read},
    ClientBuilder, IdentityToken, Session, SessionActivity, SessionPollResult,
    SubscriptionCallbacks, UARequest,
};
use futures::{pin_mut, FutureExt, StreamExt};
use opcua_crypto::{CertificateStore, SecurityPolicy, X509Data};
use opcua_server::{
    address_space::{AccessLevel, VariableBuilder},
    diagnostics::NamespaceMetadata,
    node_manager::memory::{simple_node_manager, SimpleNodeManager},
    ServerBuilder, ANONYMOUS_USER_TOKEN_ID,
};
use opcua_types::{
    ApplicationDescription, ApplicationType, ByteString, DataTypeId, EndpointDescription,
    MessageSecurityMode, MonitoredItemCreateRequest, NodeId, ObjectId, ReadValueId, StatusCode,
    TimestampsToReturn, UserTokenPolicy, Variant, WriteValue,
};
use std::{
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
        CertificateStore::new_with_x509_data(path, false, None, None, Some(data));
    anyhow::ensure!(
        key.is_some(),
        "certificate fixture did not create a private key"
    );
    Ok((
        store,
        cert.ok_or_else(|| anyhow::anyhow!("certificate fixture did not create its certificate"))?,
    ))
}

async fn write(session: &Session, node: &NodeId, deadline: Instant) -> Result<(), StatusCode> {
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

enum PollControl {
    Pause {
        paused: oneshot::Sender<()>,
        resume: oneshot::Receiver<()>,
    },
    Stop,
}

async fn exercise(mode: MessageSecurityMode) -> anyhow::Result<()> {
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
            .join(CertificateStore::cert_file_name(&client_cert)),
        client_cert.to_der()?,
    )?;
    std::fs::write(
        client_store
            .trusted_certs_dir()
            .join(CertificateStore::cert_file_name(&server_cert)),
        server_cert.to_der()?,
    )?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let url = format!("opc.tcp://127.0.0.1:{port}/");
    let policy = if mode == MessageSecurityMode::None {
        SecurityPolicy::None
    } else {
        SecurityPolicy::Basic256Sha256
    };
    let (server, server_handle) = ServerBuilder::new()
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
        .find_map(|(index, uri)| (uri == NODE_URI).then_some(*index))
        .ok_or_else(|| anyhow::anyhow!("missing namespace"))?;
    let node = NodeId::new(ns, "write-counter");
    let count = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&count);
    manager
        .inner()
        .add_write_callback(node.clone(), move |_, _| {
            observed.fetch_add(1, Ordering::SeqCst);
            StatusCode::Good
        });
    assert!(VariableBuilder::new(&node, "Counter", "Counter")
        .data_type(DataTypeId::Int32)
        .value(0i32)
        .access_level(AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE)
        .user_access_level(AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE)
        .organized_by(ObjectId::ObjectsFolder)
        .insert(&mut *manager.address_space().write()));
    // This value exceeds the negotiated receive chunk size in every security mode.
    let fragmented_node = NodeId::new(ns, "fragmented-value");
    assert!(
        VariableBuilder::new(&fragmented_node, "Fragmented", "Fragmented")
            .data_type(DataTypeId::String)
            .value("x".repeat(20_000))
            .organized_by(ObjectId::ObjectsFolder)
            .insert(&mut *manager.address_space().write())
    );
    let server_task = tokio::spawn(server.run_with(listener));
    let result = async {
        let mut client = ClientBuilder::new().application_name("Deadline client").application_uri(CLIENT_URI).product_uri(CLIENT_URI)
            .pki_dir(&client_path).create_sample_keypair(false).trust_server_certs(false).verify_server_certs(true)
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
            let values = fragmented.results.ok_or_else(|| anyhow::anyhow!("fragmented Read omitted its results"))?;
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
            if let Some(sender) = session.channel().request_send.load().as_deref() {
                println!("actual retained native queue before reclamation: {}", sender.queue_len());
            }
            let mut overflow = Box::pin(Read::new(&session).node(node.clone().into())
                .deadline(Instant::now() + Duration::from_secs(10)).send(session.channel()));
            let rejected = matches!(overflow.as_mut().now_or_never(), Some(Err(StatusCode::BadTcpNotEnoughResources)));
            drop(overflow);
            let mut governed = Box::pin(Write::new(&session)
                .node(WriteValue::value_attr(node.clone(), Variant::Int32(99)))
                .deadline(Instant::now() + Duration::from_secs(2))
                .prepare(session.channel()));
            let write_rejected_before_grant = matches!(governed.as_mut().now_or_never(), Some(Err(StatusCode::BadTcpNotEnoughResources)));
            drop(governed);
            assert!(write_rejected_before_grant, "native control admission did not reject before an SDK grant could run");
            admission_resume.send(()).map_err(|_| anyhow::anyhow!("native transport pause owner disappeared"))?;
            timeout(Duration::from_secs(2), async {
                loop {
                    let result = Read::new(&session).node(node.clone().into())
                        .deadline(Instant::now() + Duration::from_secs(1)).send(session.channel()).await;
                    if matches!(result, Err(StatusCode::BadTcpNotEnoughResources)) {
                        tokio::task::yield_now().await;
                    } else { break result; }
                }
            }).await??;
            anyhow::ensure!(rejected, "cancelled caller futures freed pending-request capacity while 64 native queue owners still retained their payloads");
            assert_eq!(count.load(Ordering::SeqCst), 1, "admission probe executed a control");
            let sid = session.create_subscription(
                CreateSubscription::new(&session).deadline(Instant::now() + Duration::from_secs(2)),
                Box::new(SubscriptionCallbacks::new(|_| {}, |_, _| {}, |_, _| {})),
            ).await?;
            // Pausing the actual native transport keeps a live caller's request queued.
            let (paused, ready) = oneshot::channel();
            let (resume, resumed) = oneshot::channel();
            control.send(PollControl::Pause { paused, resume: resumed }).await?;
            ready.await?;
            assert!(matches!(session.create_subscription(
                CreateSubscription::new(&session).deadline(Instant::now() + Duration::from_millis(60)),
                Box::new(SubscriptionCallbacks::new(|_| {}, |_, _| {}, |_, _| {})),
            ).await, Err(StatusCode::BadTimeout)));
            assert!(matches!(session.create_monitored_items(
                CreateMonitoredItems::new(sid, &session)
                    .items_to_create(vec![node.clone().into()])
                    .timestamps_to_return(TimestampsToReturn::Both)
                    .deadline(Instant::now() + Duration::from_millis(60)),
            ).await, Err(StatusCode::BadTimeout)));
            {
                let subscriptions = session.subscription_state().lock();
                assert_eq!(subscriptions.len(), 1);
                let subscription = subscriptions.get(sid).ok_or_else(|| anyhow::anyhow!("subscription owner lost"))?;
                assert_eq!(subscription.monitored_items().count(), 0, "abandoned pre-insertion leaked a monitored item");
            }
            assert_eq!(write(&session, &node, Instant::now() + Duration::from_millis(60)).await, Err(StatusCode::BadTimeout));
            let cancelled_session = Arc::clone(&session);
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
                    .items_to_create(vec![node.clone().into()])
                    .timestamps_to_return(TimestampsToReturn::Both)
                    .deadline(Instant::now() + Duration::from_secs(2)),
            ).await?;
            assert_eq!(monitored.len(), 1);
            assert!(monitored[0].result.status_code.is_good());
            let (channel_id, token_id) = { let secure = session.channel().secure_channel.read(); (secure.secure_channel_id(), secure.token_id()) };
            // The stack uses a wall clock to decide renewal, so this is real elapsed time.
            timeout(Duration::from_secs(3), async {
                loop {
                    if session.channel().secure_channel.read().should_renew_security_token() { break; }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await?;
            let renewal_owner = session.channel().issue_channel_lock.lock().await;
            assert_eq!(write(&session, &node, Instant::now() + Duration::from_millis(60)).await, Err(StatusCode::BadTimeout));
            drop(renewal_owner);
            write(&session, &node, Instant::now() + Duration::from_secs(2)).await?;
            assert_eq!(count.load(Ordering::SeqCst), 3, "expired request behind renewal reached the peer");
            let secure = session.channel().secure_channel.read();
            assert_eq!(secure.secure_channel_id(), channel_id, "renewal must not be a reconnect");
            assert_ne!(secure.token_id(), token_id, "a successful write must use the renewed token");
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
    exercise(MessageSecurityMode::None).await
}
#[tokio::test]
async fn real_tcp_sign_enforces_queue_cancellation_deadline_and_token_renewal() -> anyhow::Result<()>
{
    exercise(MessageSecurityMode::Sign).await
}
#[tokio::test]
async fn real_tcp_sign_and_encrypt_enforces_queue_cancellation_deadline_and_token_renewal(
) -> anyhow::Result<()> {
    exercise(MessageSecurityMode::SignAndEncrypt).await
}

/// Exercise real service and Publish boundaries independently of queue-saturation timing.
async fn exercise_ranges(mode: MessageSecurityMode) -> anyhow::Result<()> {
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
            .join(CertificateStore::cert_file_name(&client_cert)),
        client_cert.to_der()?,
    )?;
    std::fs::write(
        client_store
            .trusted_certs_dir()
            .join(CertificateStore::cert_file_name(&server_cert)),
        server_cert.to_der()?,
    )?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let url = format!("opc.tcp://127.0.0.1:{port}/");
    let policy = if mode == MessageSecurityMode::None {
        SecurityPolicy::None
    } else {
        SecurityPolicy::Basic256Sha256
    };
    let (server, handle) = ServerBuilder::new()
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
        .find_map(|(index, uri)| (uri == NODE_URI).then_some(*index))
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
        anyhow::ensure!(
            VariableBuilder::new(id, name, name)
                .data_type(data_type)
                .value(value)
                .access_level(AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE)
                .user_access_level(AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE)
                .organized_by(ObjectId::ObjectsFolder)
                .insert(&mut *manager.address_space().write()),
            "range node insert failed"
        );
    }
    let server_task = tokio::spawn(server.run_with(listener));
    let outcome = async {
        let mut client = ClientBuilder::new()
            .application_name("Range client")
            .application_uri(CLIENT_URI)
            .product_uri(CLIENT_URI)
            .pki_dir(&client_path)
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
        let poll = event_loop.spawn();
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
                .results
                .ok_or_else(|| anyhow::anyhow!("missing range readback"))?;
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
                    Box::new(SubscriptionCallbacks::new(
                        |_| {},
                        move |value, _| {
                            assert!(
                                samples.try_send(value).is_ok(),
                                "bounded range notification observer overflow"
                            );
                        },
                        |_, _| {},
                    )),
                )
                .await?;
            let mut valid: MonitoredItemCreateRequest = matrix.clone().into();
            valid.item_to_monitor.index_range = "1:2,0:1".into();
            let mut invalid = valid.clone();
            invalid.item_to_monitor.index_range = "3:2".into();
            let monitored = session
                .create_monitored_items(
                    CreateMonitoredItems::new(sid, &session)
                        .items_to_create(vec![invalid, valid])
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
        checks?;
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
        let mut client = ClientBuilder::new()
            .application_name("Independent range client")
            .application_uri("urn:ng:range-independent-client")
            .product_uri(CLIENT_URI)
            .pki_dir(pki.path())
            .create_sample_keypair(true)
            .trust_server_certs(true)
            .verify_server_certs(false)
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
        let poll = event_loop.spawn();
        let checks = async {
            anyhow::ensure!(
                timeout(Duration::from_secs(10), session.wait_for_connection()).await?,
                "independent C session did not activate"
            );
            let namespaces = session.read_namespace_array().await?;
            let ns = namespaces
                .get_index("urn:ng:range-reference")
                .ok_or_else(|| anyhow::anyhow!("independent namespace identity missing"))?;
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
                .results
                .ok_or_else(|| anyhow::anyhow!("missing independent short-write status"))?;
            anyhow::ensure!(
                status.len() == 1 && status[0].is_bad(),
                "C must reject incomplete range input"
            );
            let unchanged = Read::new(&session)
                .node(matrix.clone().into())
                .deadline(Instant::now() + Duration::from_secs(5))
                .send(session.channel())
                .await?
                .results
                .ok_or_else(|| anyhow::anyhow!("missing independent unchanged readback"))?;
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
                    Box::new(SubscriptionCallbacks::new(
                        |_| {},
                        move |value, _| {
                            assert!(
                                samples.try_send(value).is_ok(),
                                "independent observation overflow"
                            );
                        },
                        |_, _| {},
                    )),
                )
                .await?;
            let mut item: MonitoredItemCreateRequest = matrix.into();
            item.item_to_monitor.index_range = "1:2,0:1".into();
            let created = session
                .create_monitored_items(
                    CreateMonitoredItems::new(sid, &session)
                        .items_to_create(vec![item])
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
