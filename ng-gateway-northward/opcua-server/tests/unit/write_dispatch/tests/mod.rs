//! OPC UA write dispatch and reply ownership regressions.

use super::*;
use crate::{
    pki::{prepare_for_runtime, CertIntent},
    protocol::{make_node_id, validate_advertised_endpoints},
    server::{OpcuaServerRuntime, OpcuaServerRuntimeStartParams},
};
use mpsc::Receiver;
use ng_gateway_runtime::admission::ByteBudget as AdmissionByteBudget;
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    control_operation::ControlReceipt,
    error::{NorthwardError, NorthwardResult},
    northward::{
        model::{PointSnapshot, WritePointError, WritePointResponse, WritePointResponseTarget},
        runtime_api::{PointChanges, PointList, ScopeChanges},
        NorthwardData, NorthwardEvent, NorthwardIngress,
    },
    southward::types::{AccessMode, DataPointType},
    transform::Transform,
};
use opcua_client::{ClientBuilder, IdentityToken};
use opcua_nodes::AccessLevel;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    AttributeId, ContextOwned, ReadValueId, TimestampsToReturn, WriteValue,
};

#[path = "reply_receiving.rs"]
mod reply_receiving_tests;
use ng_gateway_models::control::state::ControlOperationState;

use std::{
    alloc::Layout,
    error::Error as StdError,
    future::{poll_fn, Future},
    net::TcpListener,
    pin::Pin,
    task::Poll,
};
use tokio::{sync::mpsc, time};

struct Runtime(Arc<PointMeta>);
#[async_trait::async_trait]
impl NorthwardRuntimeApi for Runtime {
    fn get_point_meta(&self, id: i32) -> NorthwardResult<Option<PointSnapshot>> {
        Ok((id == self.0.point_id).then(|| PointSnapshot::Local(Arc::clone(&self.0))))
    }
    fn get_point_meta_by_path(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> NorthwardResult<Option<PointSnapshot>> {
        Ok(None)
    }
    fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
        Err(NorthwardError::NotConnected)
    }
    fn list_point_meta(&self) -> NorthwardResult<PointList> {
        Ok(PointList::Local(vec![PointSnapshot::Local(Arc::clone(
            &self.0,
        ))]))
    }
    fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
        Err(NorthwardError::NotConnected)
    }
}

fn point_meta(kind: DataType, transform: Transform) -> Arc<PointMeta> {
    Arc::new(PointMeta {
        point_id: 7,
        device_id: 3,
        channel_id: 1,
        channel_name: "channel".into(),
        device_name: "device".into(),
        point_name: "point".into(),
        point_key: "value".into(),
        data_type: kind,
        point_type: DataPointType::Telemetry,
        access_mode: AccessMode::ReadWrite,
        unit: None,
        min_value: None,
        max_value: None,
        transform,
        description: None,
    })
}

fn fixture(
    kind: DataType,
    count: usize,
    bytes: usize,
    transform: Transform,
) -> NorthwardResult<(WriteDispatcher, Receiver<NorthwardIngress>, NodeId, Uuid)> {
    let config = Arc::new(OpcuaServerPluginConfig {
        write_max_pending: count,
        write_max_value_bytes: bytes,
        write_max_pending_value_bytes: bytes,
        ..Default::default()
    });
    let meta = point_meta(kind, transform);
    let budget = {
        let root = AdmissionByteBudget::control_bytes().expect("test root layout");
        AdmissionByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let cache = Arc::new(NodeCache::new(&budget));
    let incarnation = Uuid::new_v4();
    cache.begin_attempt(incarnation);
    let node = NodeId::new(2, "value");
    let admitted = Decoded::cloned(&node, DecodeScope::new(&budget)).map_err(|error| {
        NorthwardError::ValidationFailed {
            reason: error.to_string(),
        }
    })?;
    cache
        .materialize(incarnation, meta.as_ref(), admitted, |_, _| Ok(()))
        .map_err(|error| NorthwardError::ValidationFailed {
            reason: error.to_string(),
        })?;
    let (sender, receiver) = mpsc::channel(1);
    let dispatcher = WriteDispatcher::new(config, Arc::new(Runtime(meta)), cache, sender.into())?;
    Ok((dispatcher, receiver, node, incarnation))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicitly_enabled_anonymous_none_endpoint_dispatches_a_writable_point(
) -> Result<(), Box<dyn StdError>> {
    let root = tempfile::tempdir()?;
    let budget = AdmissionByteBudget::try_new(
        AdmissionByteBudget::control_bytes()? + ContextOwned::DEFAULT_ALLOCATION_BYTES,
    )?;
    let bind = TcpListener::bind("127.0.0.1:0")?;
    let address = bind.local_addr()?;
    let url = format!("opc.tcp://{address}/");
    let config = Arc::new(OpcuaServerPluginConfig {
        bind_addr: address.to_string(),
        advertised_endpoints: vec![url.clone()],
        allow_no_security_endpoint: true,
        ..Default::default()
    });
    let pki_dir = root.path().join("server");
    let endpoints = validate_advertised_endpoints(&config.advertised_endpoints)?;
    let summary = tokio::task::block_in_place(|| {
        prepare_for_runtime(
            &pki_dir,
            "test",
            &config.product_uri,
            &CertIntent::new(&config.application_uri, &endpoints),
            config.cert_expiry_warn_days,
            1,
            &budget,
        )
    })?;
    let meta = point_meta(DataType::Boolean, Transform::default());
    let cache = Arc::new(NodeCache::new(&budget));
    let incarnation = Uuid::new_v4();
    cache.begin_attempt(incarnation);
    let (sender, mut receiver) = mpsc::channel(1);
    let dispatcher = Arc::new(WriteDispatcher::new(
        Arc::clone(&config),
        Arc::new(Runtime(Arc::clone(&meta))),
        Arc::clone(&cache),
        sender.into(),
    )?);
    drop(bind);
    let mut server = OpcuaServerRuntime::start(OpcuaServerRuntimeStartParams {
        app_id: 1,
        incarnation,
        allocation_budget: budget.clone(),
        config,
        write_dispatch: Arc::clone(&dispatcher),
        cert_summary: Arc::new(summary),
        pki_dir,
        shutdown: CancellationToken::new(),
    })
    .await?;
    let exchange = time::timeout(Duration::from_secs(15), async {
        server.wait_running().await?;
        let id = make_node_id(server.namespace_index(), &meta, DecodeScope::new(&budget))?;
        let binding = cache.materialize(incarnation, &meta, id, |node, previous| {
            server.upsert_point_node(node, previous)
        })?;
        let mut client = ClientBuilder::new(root.path().join("client"), budget.clone())
            .application_name("test client")
            .application_uri("urn:test:anonymous-write")
            .create_sample_keypair(false)
            .session_retry_limit(0)
            .client()
            .map_err(|errors| errors.join(", "))?;
        let (session, event_loop) = client
            .connect_to_matching_endpoint(url.as_str(), IdentityToken::Anonymous).await?;
        let write = async {
            if !session.wait_for_connection().await {
                return Err("anonymous session failed to activate".into());
            }
            let node = binding.node_id.as_ref();
            let access = session.read(
                &[ReadValueId::new(node.clone(), AttributeId::UserAccessLevel)],
                TimestampsToReturn::Neither, 0.0,
            ).await?;
            let expected = AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE;
            assert_eq!(access[0].value, Some(Variant::Byte(expected.bits())));
            let values = [WriteValue::value_attr(node.clone(), Variant::Boolean(true))];
            let mut pending = Box::pin(session.write(&values));
            let ingress = tokio::select! {
                ingress = receiver.recv() => ingress.ok_or("host ingress closed")?,
                result = &mut pending => return Err(format!("write completed before dispatch: {:?}", result?.as_slice()).into()),
            };
            let (input, _, _) = ingress.into_parts();
            let Ok(NorthwardEvent::WritePoint(intent)) = input.event else {
                return Err("expected point write".into());
            };
            assert_eq!(intent.point_id, meta.point_id);
            assert_eq!(intent.value, NGValue::Boolean(true));
            dispatcher.on_write_point_response(Arc::new(
                NorthwardData::WritePointResponse(response(intent, ControlOperationState::ProtocolSucceeded))
            ).into())?;
            assert_eq!(pending.await?.as_slice(), &[StatusCode::Good]);
            session.disconnect().await?;
            Ok::<_, Box<dyn StdError>>(())
        };
        let driver = async {
            let status = event_loop.run().await;
            if status != StatusCode::Good {
                return Err(format!("anonymous event loop failed: {status:?}").into());
            }
            Ok::<_, Box<dyn StdError>>(())
        };
        tokio::try_join!(write, driver)?;
        Ok::<_, Box<dyn StdError>>(())
    }).await;
    server.shutdown().await?;
    exchange??;
    Ok(())
}

#[tokio::test]
async fn logical_variant_enters_host_control_without_applying_inverse_transform(
) -> Result<(), Box<dyn StdError>> {
    let (dispatcher, mut receiver, node, incarnation) = fixture(
        DataType::Float32,
        1,
        32,
        Transform {
            transform_data_type: Some(DataType::Float64),
            transform_scale: Some(2.0),
            ..Default::default()
        },
    )?;
    let cancel = CancellationToken::new();
    let value = Variant::Double(12.5);
    let mut first = Box::pin(dispatcher.dispatch_write(
        incarnation,
        &node,
        &value,
        {
            let received_at = Instant::now();
            WriteTiming {
                received_at,
                deadline: received_at
                    .checked_add(Duration::from_secs(30))
                    .ok_or_else(|| NorthwardError::ConfigurationError {
                        message: "Test service deadline overflow".into(),
                    })?,
            }
        },
        &cancel,
    ));
    assert_waiting(first.as_mut()).await;
    let intent = request(&mut receiver)?;
    assert_eq!(intent.value, NGValue::Float64(12.5));
    dispatcher.on_write_point_response(
        Arc::new(NorthwardData::WritePointResponse(response(
            intent,
            ControlOperationState::ProtocolSucceeded,
        )))
        .into(),
    )?;
    assert_eq!(first.await?, StatusCode::Good);
    Ok(())
}

async fn assert_waiting<F: Future>(mut future: Pin<&mut F>) {
    poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

#[tokio::test]
async fn uncommitted_runtime_definition_cannot_enqueue_a_host_write(
) -> Result<(), Box<dyn StdError>> {
    let (mut dispatcher, mut receiver, node, incarnation) =
        fixture(DataType::Boolean, 1, 16, Transform::default())?;
    let original = dispatcher
        .runtime
        .get_point_meta(7)
        .expect("fixture metadata lookup")
        .expect("fixture point");
    let mut replacement = original.as_ref().clone();
    replacement.point_name = "not committed to the native model".into();
    dispatcher.runtime = Arc::new(Runtime(Arc::new(replacement)));
    assert_eq!(
        dispatcher
            .dispatch_write(
                incarnation,
                &node,
                &Variant::Boolean(true),
                {
                    let received_at = Instant::now();
                    WriteTiming {
                        received_at,
                        deadline: received_at
                            .checked_add(Duration::from_secs(30))
                            .ok_or_else(|| NorthwardError::ConfigurationError {
                                message: "Test service deadline overflow".into(),
                            })?,
                    }
                },
                &CancellationToken::new()
            )
            .await?,
        StatusCode::BadInvalidState
    );
    assert!(receiver.try_recv().is_err());
    assert!(dispatcher
        .pending
        .lock()
        .map_err(owner_error)?
        .requests
        .is_empty());
    Ok(())
}

/// Construct an actually admitted native host reply in this fixture's existing domain.
fn response(request: WritePoint, state: ControlOperationState) -> WritePointResponse {
    let original = ByteBudget::try_new(1024 * 1024).expect("host test response quota");
    let receiving = response_credit(&original, &request.request_id, ["device", "value"]);
    let reason = receiving
        .format(format_args!("test host evidence"))
        .expect("fixture diagnostic admission");
    WritePointResponse::operation(
        WritePointResponseTarget {
            request_id: request.request_id,
            point_id: request.point_id,
            device_id: 3,
            device_name: "device".into(),
            point_key: "value".into(),
        },
        ControlReceipt {
            operation_id: Uuid::new_v4().try_into().expect("fixture operation"),
            state,
            phase: None,
            reason,
            evidence: None,
        },
        Utc::now(),
        receiving,
    )
}

/// Receive existing correlation text and admit both label Arcs plus the final data Arc.
fn response_credit(
    original: &ByteBudget,
    request_id: &String,
    labels: [&str; 2],
) -> Shared<DataLease> {
    let receiving = Shared::try_new(original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })
    .expect("fixture response receipt admission");
    let mut bytes = request_id.capacity();
    for label in labels {
        let layout = Layout::new::<[usize; 2]>()
            .extend(Layout::array::<u8>(label.len()).expect("fixture label layout"))
            .expect("fixture Arc layout")
            .0
            .pad_to_align();
        bytes = bytes
            .checked_add(layout.size())
            .expect("fixture label bytes");
    }
    let layout = Layout::new::<[usize; 2]>()
        .extend(Layout::new::<NorthwardData>())
        .expect("fixture data Arc layout")
        .0
        .pad_to_align();
    receiving
        .grow(
            bytes
                .checked_add(layout.size())
                .expect("fixture response bytes"),
        )
        .expect("fixture response data admission");
    receiving
}

fn request(receiver: &mut Receiver<NorthwardIngress>) -> NorthwardResult<WritePoint> {
    match receiver.try_recv().map(|ingress| ingress.into_parts()) {
        Ok((input, None, _)) if input.broker.is_none() => match input.event {
            Ok(NorthwardEvent::WritePoint(request)) => Ok(request),
            other => Err(NorthwardError::GatewayError {
                reason: format!("unexpected reserved event {other:?}"),
            }),
        },
        other => Err(NorthwardError::GatewayError {
            reason: format!("expected admitted write, got {other:?}"),
        }),
    }
}

#[tokio::test]
async fn cancelling_before_queue_admission_releases_count_and_bytes(
) -> Result<(), Box<dyn StdError>> {
    let (dispatcher, mut receiver, node, incarnation) =
        fixture(DataType::Boolean, 2, 32, Transform::default())?;
    let cancel = CancellationToken::new();
    let value = Variant::Boolean(true);
    let mut first = Box::pin(dispatcher.dispatch_write(
        incarnation,
        &node,
        &value,
        {
            let received_at = Instant::now();
            WriteTiming {
                received_at,
                deadline: received_at
                    .checked_add(Duration::from_secs(30))
                    .ok_or_else(|| NorthwardError::ConfigurationError {
                        message: "Test service deadline overflow".into(),
                    })?,
            }
        },
        &cancel,
    ));
    assert_waiting(first.as_mut()).await;
    let mut blocked = Box::pin(dispatcher.dispatch_write(
        incarnation,
        &node,
        &value,
        {
            let received_at = Instant::now();
            WriteTiming {
                received_at,
                deadline: received_at
                    .checked_add(Duration::from_secs(30))
                    .ok_or_else(|| NorthwardError::ConfigurationError {
                        message: "Test service deadline overflow".into(),
                    })?,
            }
        },
        &cancel,
    ));
    assert_waiting(blocked.as_mut()).await;
    assert_eq!(
        dispatcher
            .pending
            .lock()
            .map_err(owner_error)?
            .requests
            .len(),
        2
    );
    drop(blocked);
    assert_eq!(
        dispatcher
            .pending
            .lock()
            .map_err(owner_error)?
            .requests
            .len(),
        1
    );
    assert_eq!(
        dispatcher.pending.lock().map_err(owner_error)?.value_bytes,
        16
    );
    dispatcher.on_write_point_response(
        Arc::new(NorthwardData::WritePointResponse(response(
            request(&mut receiver)?,
            ControlOperationState::ServiceAccepted,
        )))
        .into(),
    )?;
    assert_eq!(first.await?, StatusCode::GoodCompletesAsynchronously);
    assert!(receiver.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn admitted_caller_cancellation_retains_bounded_host_ownership_until_late_response(
) -> Result<(), Box<dyn StdError>> {
    let (dispatcher, mut receiver, node, incarnation) =
        fixture(DataType::Boolean, 1, 16, Transform::default())?;
    let cancel = CancellationToken::new();
    let value = Variant::Boolean(true);
    let received = Instant::now();
    let mut first = Box::pin(
        dispatcher.dispatch_write(
            incarnation,
            &node,
            &value,
            WriteTiming {
                received_at: received,
                deadline: (received)
                    .checked_add(Duration::from_secs(30))
                    .ok_or_else(|| NorthwardError::ConfigurationError {
                        message: "Test service deadline overflow".into(),
                    })?,
            },
            &cancel,
        ),
    );
    assert_waiting(first.as_mut()).await;
    let admitted = request(&mut receiver)?;
    assert_eq!(admitted.received_at, received);
    assert_ne!(admitted.request_id, admitted.idempotency_key.as_ref());
    drop(first);
    assert!(matches!(
        dispatcher
            .dispatch_write(
                incarnation,
                &node,
                &value,
                {
                    let received_at = Instant::now();
                    WriteTiming {
                        received_at,
                        deadline: received_at
                            .checked_add(Duration::from_secs(30))
                            .ok_or_else(|| NorthwardError::ConfigurationError {
                                message: "Test service deadline overflow".into(),
                            })?,
                    }
                },
                &cancel
            )
            .await,
        Err(WriteDispatchFailure {
            cause: NorthwardError::ResourceExhausted { .. },
            ..
        })
    ));
    let replacement_listener = dispatcher.clone();
    let mut mismatched = response(admitted.clone(), ControlOperationState::ProtocolSucceeded);
    mismatched.point_id = 88;
    assert!(replacement_listener
        .on_write_point_response(Arc::new(NorthwardData::WritePointResponse(mismatched)).into())
        .is_err());
    assert_eq!(
        dispatcher
            .pending
            .lock()
            .map_err(owner_error)?
            .requests
            .len(),
        1
    );
    replacement_listener.on_write_point_response(
        Arc::new(NorthwardData::WritePointResponse(response(
            admitted,
            ControlOperationState::ProtocolSucceeded,
        )))
        .into(),
    )?;
    assert!(dispatcher
        .pending
        .lock()
        .map_err(owner_error)?
        .requests
        .is_empty());
    assert_eq!(
        dispatcher.pending.lock().map_err(owner_error)?.value_bytes,
        0
    );
    Ok(())
}

#[tokio::test]
async fn variable_payload_budget_is_shared_and_oversized_values_never_enter_the_queue(
) -> Result<(), Box<dyn StdError>> {
    let (dispatcher, mut receiver, node, incarnation) =
        fixture(DataType::String, 3, 32, Transform::default())?;
    let cancel = CancellationToken::new();
    let value = Variant::String("x".repeat(32).into());
    let mut first = Box::pin(dispatcher.dispatch_write(
        incarnation,
        &node,
        &value,
        {
            let received_at = Instant::now();
            WriteTiming {
                received_at,
                deadline: received_at
                    .checked_add(Duration::from_secs(30))
                    .ok_or_else(|| NorthwardError::ConfigurationError {
                        message: "Test service deadline overflow".into(),
                    })?,
            }
        },
        &cancel,
    ));
    assert_waiting(first.as_mut()).await;
    assert!(matches!(
        dispatcher
            .dispatch_write(
                incarnation,
                &node,
                &Variant::String("x".into()),
                {
                    let received_at = Instant::now();
                    WriteTiming {
                        received_at,
                        deadline: received_at
                            .checked_add(Duration::from_secs(30))
                            .ok_or_else(|| NorthwardError::ConfigurationError {
                                message: "Test service deadline overflow".into(),
                            })?,
                    }
                },
                &cancel
            )
            .await,
        Err(WriteDispatchFailure {
            cause: NorthwardError::ResourceExhausted { .. },
            ..
        })
    ));
    dispatcher.on_write_point_response(
        Arc::new(NorthwardData::WritePointResponse(response(
            request(&mut receiver)?,
            ControlOperationState::ProtocolSucceeded,
        )))
        .into(),
    )?;
    assert_eq!(first.await?, StatusCode::Good);
    assert!(matches!(
        dispatcher
            .dispatch_write(
                incarnation,
                &node,
                &Variant::String("x".repeat(33).into()),
                {
                    let received_at = Instant::now();
                    WriteTiming {
                        received_at,
                        deadline: received_at
                            .checked_add(Duration::from_secs(30))
                            .ok_or_else(|| NorthwardError::ConfigurationError {
                                message: "Test service deadline overflow".into(),
                            })?,
                    }
                },
                &cancel
            )
            .await,
        Err(WriteDispatchFailure {
            cause: NorthwardError::ResourceExhausted { .. },
            ..
        })
    ));
    assert!(receiver.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn old_batch_deadline_and_cancelled_session_cannot_enqueue_a_later_node(
) -> Result<(), Box<dyn StdError>> {
    let (dispatcher, mut receiver, node, incarnation) =
        fixture(DataType::Boolean, 1, 16, Transform::default())?;
    let cancel = CancellationToken::new();
    let value = Variant::Boolean(true);
    let entered = Instant::now() - Duration::from_secs(6);
    assert!(matches!(
        dispatcher
            .dispatch_write(
                incarnation,
                &node,
                &value,
                WriteTiming {
                    received_at: entered,
                    deadline: (entered)
                        .checked_add(Duration::from_secs(30))
                        .ok_or_else(|| NorthwardError::ConfigurationError {
                            message: "Test service deadline overflow".into(),
                        })?
                },
                &cancel
            )
            .await,
        Err(WriteDispatchFailure {
            cause: NorthwardError::Timeout { .. },
            ..
        })
    ));
    cancel.cancel();
    assert!(matches!(
        dispatcher
            .dispatch_write(
                incarnation,
                &node,
                &value,
                {
                    let received_at = Instant::now();
                    WriteTiming {
                        received_at,
                        deadline: received_at
                            .checked_add(Duration::from_secs(30))
                            .ok_or_else(|| NorthwardError::ConfigurationError {
                                message: "Test service deadline overflow".into(),
                            })?,
                    }
                },
                &cancel
            )
            .await,
        Err(WriteDispatchFailure {
            cause: NorthwardError::NotConnected,
            ..
        })
    ));
    assert!(receiver.try_recv().is_err());
    assert!(dispatcher
        .pending
        .lock()
        .map_err(owner_error)?
        .requests
        .is_empty());
    Ok(())
}

#[tokio::test]
async fn host_admission_rejection_without_device_metadata_releases_the_original_request(
) -> Result<(), Box<dyn StdError>> {
    let (dispatcher, mut receiver, node, incarnation) =
        fixture(DataType::Boolean, 1, 16, Transform::default())?;
    let cancel = CancellationToken::new();
    let value = Variant::Boolean(true);
    let mut first = Box::pin(dispatcher.dispatch_write(
        incarnation,
        &node,
        &value,
        {
            let received_at = Instant::now();
            WriteTiming {
                received_at,
                deadline: received_at
                    .checked_add(Duration::from_secs(30))
                    .ok_or_else(|| NorthwardError::ConfigurationError {
                        message: "Test service deadline overflow".into(),
                    })?,
            }
        },
        &cancel,
    ));
    assert_waiting(first.as_mut()).await;
    let admitted = request(&mut receiver)?;
    let original = ByteBudget::try_new(1024 * 1024)?;
    let receiving = response_credit(&original, &admitted.request_id, ["", ""]);
    let message = receiving.format(format_args!("host admission is full"))?;
    dispatcher.on_write_point_response(
        Arc::new(NorthwardData::WritePointResponse(
            WritePointResponse::rejected(
                WritePointResponseTarget {
                    request_id: admitted.request_id,
                    point_id: admitted.point_id,
                    device_id: 0,
                    device_name: "".into(),
                    point_key: "".into(),
                },
                WritePointError::new(WritePointErrorKind::ResourceExhausted, message),
                Utc::now(),
                receiving,
            ),
        ))
        .into(),
    )?;
    assert!(matches!(
        first.await,
        Err(WriteDispatchFailure {
            cause: NorthwardError::ResourceExhausted { .. },
            ..
        })
    ));
    assert!(dispatcher
        .pending
        .lock()
        .map_err(owner_error)?
        .requests
        .is_empty());
    Ok(())
}
/// A recent bridge entry cannot renew an already expired native service deadline.
#[tokio::test]
async fn original_service_deadline_refuses_recent_bridge_entry_before_host_admission(
) -> Result<(), Box<dyn StdError>> {
    let (dispatcher, mut receiver, node, incarnation) =
        fixture(DataType::Boolean, 2, 32, Transform::default())?;
    let received_at = Instant::now();
    let timing = WriteTiming {
        received_at,
        deadline: received_at - Duration::from_nanos(1),
    };
    let result = dispatcher
        .dispatch_write(
            incarnation,
            &node,
            &Variant::Boolean(true),
            timing,
            &CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        result,
        Err(WriteDispatchFailure {
            cause: NorthwardError::Timeout { .. },
            ..
        })
    ));
    assert!(receiver.try_recv().is_err());
    assert!(dispatcher
        .pending
        .lock()
        .map_err(owner_error)?
        .requests
        .is_empty());
    Ok(())
}

/// The original service budget bounds queue admission even when the host maximum is much longer.
#[tokio::test]
async fn original_service_deadline_bounds_full_host_queue_without_late_submission(
) -> Result<(), Box<dyn StdError>> {
    let (dispatcher, mut receiver, node, incarnation) =
        fixture(DataType::Boolean, 2, 32, Transform::default())?;
    let cancel = CancellationToken::new();
    let value = Variant::Boolean(true);
    let entered = Instant::now();
    let mut first = Box::pin(dispatcher.dispatch_write(
        incarnation,
        &node,
        &value,
        WriteTiming {
            received_at: entered,
            deadline: entered + Duration::from_secs(2),
        },
        &cancel,
    ));
    assert_waiting(first.as_mut()).await;
    let received = Instant::now();
    let second = dispatcher.dispatch_write(
        incarnation,
        &node,
        &value,
        WriteTiming {
            received_at: received,
            deadline: received + Duration::from_millis(25),
        },
        &cancel,
    );
    let result = time::timeout(Duration::from_millis(250), second)
        .await
        .expect("original service deadline must bound host queue admission");
    assert!(matches!(
        result,
        Err(WriteDispatchFailure {
            cause: NorthwardError::Timeout { .. },
            ..
        })
    ));
    assert_eq!(
        dispatcher
            .pending
            .lock()
            .map_err(owner_error)?
            .requests
            .len(),
        1,
        "unsubmitted timed-out write retained admission ownership"
    );
    let intent = request(&mut receiver)?;
    assert!(
        receiver.try_recv().is_err(),
        "expired request was submitted to host queue"
    );
    dispatcher.on_write_point_response(
        Arc::new(NorthwardData::WritePointResponse(response(
            intent,
            ControlOperationState::ProtocolSucceeded,
        )))
        .into(),
    )?;
    assert_eq!(first.await?, StatusCode::Good);
    assert!(dispatcher
        .pending
        .lock()
        .map_err(owner_error)?
        .requests
        .is_empty());
    Ok(())
}

/// SDK intent authority reaches Core unchanged, including the original native receipt instant.
#[tokio::test]
async fn host_write_intent_retains_exact_original_receipt_and_effective_deadline(
) -> Result<(), Box<dyn StdError>> {
    for service_budget in [Duration::from_millis(100), Duration::from_secs(30)] {
        let (dispatcher, mut receiver, node, incarnation) =
            fixture(DataType::Boolean, 2, 32, Transform::default())?;
        let cancel = CancellationToken::new();
        let value = Variant::Boolean(true);
        let received_at = Instant::now() - Duration::from_millis(10);
        let original_deadline = received_at + service_budget;
        let host_max = Duration::from_millis(dispatcher.config.write_timeout_ms);
        let expected_deadline = received_at + service_budget.min(host_max);
        let mut write = Box::pin(dispatcher.dispatch_write(
            incarnation,
            &node,
            &value,
            WriteTiming {
                received_at,
                deadline: original_deadline,
            },
            &cancel,
        ));
        assert_waiting(write.as_mut()).await;
        let intent = request(&mut receiver)?;
        assert_eq!(
            intent.received_at, received_at,
            "bridge replaced the native receipt"
        );
        let timeout = intent
            .timeout_ms
            .ok_or_else(|| NorthwardError::ConfigurationError {
                message: "Actual SDK write intent lost its deadline budget".into(),
            })?;
        assert_eq!(
            intent.received_at + Duration::from_millis(timeout),
            expected_deadline,
            "Core journal/driver authority differs from native/plugin-clamped deadline"
        );
        assert!(expected_deadline <= original_deadline);
        dispatcher.on_write_point_response(
            Arc::new(NorthwardData::WritePointResponse(response(
                intent,
                ControlOperationState::ProtocolSucceeded,
            )))
            .into(),
        )?;
        assert_eq!(write.await?, StatusCode::Good);
    }
    Ok(())
}
