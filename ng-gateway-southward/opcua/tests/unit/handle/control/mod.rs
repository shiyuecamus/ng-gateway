use ::anyhow::Result as AnyhowResult;
use serde_json::Value;
#[path = "../collection.rs"]
mod collection;

#[path = "../native_peer.rs"]
mod native_peer;

use super::*;
use crate::{
    handle::control_tests::native_peer::ControlPeer,
    node_ref::namespace_map,
    types::{OpcUaChannelConfig, SecurityMode, SecurityPolicy},
};
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    value::data_type::DataType,
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    admission::{ByteBudget as SdkBudget, ByteLease, DataLease},
    allocation::Shared,
    control::{
        ControlIdentity, ControlOutcome, ControlProgress, ControlTarget, ProtocolCompletion,
    },
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch,
        TimedIngressReceipt,
    },
    northward::NorthwardData,
    southward::opcua_client::Authentication,
    southward::{
        model::ConnectionPolicy,
        types::{DataPointType, ReportType, Status},
    },
    transform::Transform,
};
use opcua_client::{
    services::{subscriptions::PublishLimits, Read},
    transport::admission::RequestSend,
    ClientBuilder, IdentityToken, UARequest,
};
use opcua_types::{
    admission::shared::SharedDecoded, array::Array, ContextOwned, EndpointDescription,
    MessageSecurityMode, UserTokenPolicy, Variant,
};
use std::{
    num::NonZeroUsize,
    path::Path,
    sync::atomic::AtomicUsize,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
struct InactiveIngress;
impl SampleIngress for InactiveIngress {
    fn retire_generation(&self, _: IngressGeneration) -> Result<(), IngressError> {
        // This observation-only fixture has no authoritative withdrawal owner.
        Err(IngressError::RetirementUnconfirmed)
    }

    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        Err(IngressError::Inactive)
    }
    fn accept(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::Inactive)
    }
    fn accept_before(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
        _: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        Err(IngressError::Inactive)
    }
    fn accept_with_work(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
        _work: &mut IngressWork,
    ) -> Result<TimedIngressReceipt, IngressError> {
        // This observation double has no authoritative Core preparation workspace.
        match deadline {
            Some(deadline) => self.accept_before(generation, data, deadline),
            None => self
                .accept(generation, data)
                .map(|receipt| TimedIngressReceipt {
                    receipt,
                    admitted_no_later_than: Instant::now(),
                }),
        }
    }

    fn accept_patches(
        &self,
        _: IngressGeneration,
        _: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::Inactive)
    }
}

fn handle() -> OpcUaHandle {
    let channel = OpcUaChannel {
        id: 1,
        name: "test".into(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Change,
        period: None,
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: OpcUaChannelConfig {
            application_name: "test".into(),
            application_uri: "urn:test".into(),
            url: "opc.tcp://127.0.0.1:1".into(),
            server_uri: None,
            client_certificate_sha256: None,
            auth: Authentication::Anonymous,
            security_policy: SecurityPolicy::None,
            security_mode: SecurityMode::None,
            trusted_server_certs: Vec::new(),
            session_timeout: 30000,
            keep_alive_interval: 30000,
            max_failed_keep_alive_count: 3,
            subscribe_batch_size: 10,
            sampling_interval_ms: 500,
            publishing_interval_ms: 500,
            monitored_queue_size: 1,
            discard_oldest: true,
            max_concurrent_reads: 4,
            max_pending_service_requests: RequestSend::DEFAULT_SERVICE_LIMIT,
            max_pending_publish_requests: PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
            max_timeouts: 3,
        },
    };
    OpcUaHandle {
        inner: Arc::new(channel),
        session: RwLock::new(None),
        reconnect: OnceLock::new(),
        read_chunk_size: AtomicU64::new(0),
        capability_version: AtomicU64::new(0),
        namespace_version: AtomicU64::new(0),
        consecutive_timeouts: AtomicU64::new(0),
        point_catalog: Vec::new(),
        device_catalog: HashMap::new(),
        subscribe_enabled: false,
        observation: Arc::new(Tap::default()),
        subscribe_batch_size: 10,
        ingress: Arc::new(InactiveIngress),
        staging: {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        },
    }
}

#[test]
fn retired_driver_read_mode_is_rejected_before_activation() -> AnyhowResult<()> {
    let mut configuration = serde_json::to_value(&handle().inner.config)?;
    configuration["readMode"] = serde_json::json!(1);
    assert!(serde_json::from_value::<OpcUaChannelConfig>(configuration).is_err());
    Ok(())
}

#[test]
fn collection_read_window_is_finite_in_typed_and_serialized_configuration() -> AnyhowResult<()> {
    let mut configuration = serde_json::to_value(&handle().inner.config)?;
    configuration
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("configuration is not an object"))?
        .remove("maxConcurrentReads");
    let default: OpcUaChannelConfig = serde_json::from_value(configuration.clone())?;
    assert_eq!(default.max_concurrent_reads, 4);
    for window in [0, 65, usize::MAX] {
        let mut typed = default.clone();
        typed.max_concurrent_reads = window;
        assert!(matches!(
            typed.validate(),
            Err(DriverError::ConfigurationError(_))
        ));
    }
    for window in [1, 4, 64] {
        configuration["maxConcurrentReads"] = serde_json::json!(window);
        configuration["maxPendingServiceRequests"] = serde_json::json!(64_usize.max(window + 1));
        let valid: OpcUaChannelConfig = serde_json::from_value(configuration.clone())?;
        valid.validate()?;
    }
    Ok(())
}
#[test]
fn native_request_lanes_reject_zero_and_out_of_range_configurations() -> AnyhowResult<()> {
    for (field, expected) in [
        ("maxPendingPublishRequests", 16),
        ("maxPendingServiceRequests", 64),
    ] {
        let mut configuration = serde_json::to_value(&handle().inner.config)?;
        configuration
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("configuration is not an object"))?
            .remove(field);
        let defaults: OpcUaChannelConfig = serde_json::from_value(configuration.clone())?;
        assert_eq!(serde_json::to_value(defaults)?[field], expected);
        configuration[field] = serde_json::json!(0);
        assert!(serde_json::from_value::<OpcUaChannelConfig>(configuration.clone()).is_err());
        let service_lane = field == "maxPendingServiceRequests";
        let maximum = if service_lane {
            OpcUaChannelConfig::MAX_PENDING_SERVICE_REQUESTS
        } else {
            64
        };
        for limit in [maximum + 1, usize::MAX] {
            configuration[field] = serde_json::json!(limit);
            let invalid: OpcUaChannelConfig = serde_json::from_value(configuration.clone())?;
            assert!(matches!(
                invalid.validate(),
                Err(DriverError::ConfigurationError(_))
            ));
        }
        let valid_limits = if service_lane {
            [
                5_usize,
                16,
                64,
                OpcUaChannelConfig::MAX_PENDING_SERVICE_REQUESTS,
            ]
        } else {
            [1_usize, 2, 16, 64]
        };
        for limit in valid_limits {
            configuration[field] = serde_json::json!(limit);
            let valid: OpcUaChannelConfig = serde_json::from_value(configuration.clone())?;
            valid.validate()?;
        }
    }
    Ok(())
}

fn device() -> OpcUaDevice {
    OpcUaDevice {
        id: 2,
        channel_id: 1,
        device_name: "device".into(),
        device_type: "test".into(),
        status: Status::Enabled,
    }
}
fn point(reference: &str) -> DriverResult<OpcUaPoint> {
    Ok(OpcUaPoint {
        id: 3,
        device_id: 2,
        name: "point".into(),
        key: "first-alias".into(),
        r#type: DataPointType::Telemetry,
        data_type: DataType::Int32,
        access_mode: AccessMode::ReadWrite,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        node_id: reference.parse()?,
    })
}
fn namespaces(session: &Session, reordered: bool) -> DriverResult<()> {
    let mut uris = vec![
        "http://opcfoundation.org/UA/",
        "urn:server",
        "urn:physical-A",
        "urn:physical-B",
    ];
    if reordered {
        uris.swap(2, 3);
    }
    let budget = session
        .encoding_context()
        .read()
        .allocation_budget()
        .clone();
    let namespaces = namespace_map(&Array::from(uris), &budget)?;
    // Offline control fixtures install their model before a server identity exists.
    session
        .encoding_context()
        .write()
        .set_namespaces(namespaces)
        .map_err(|error| DriverError::SessionError(error.to_string()))?;
    Ok(())
}
fn session(path: &Path) -> AnyhowResult<SharedDecoded<Session>> {
    let mut client = ClientBuilder::new(path, {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    })
    .application_name("resolver fixture")
    .application_uri("urn:resolver-fixture")
    .create_sample_keypair(false)
    .client()
    .map_err(|e| anyhow::anyhow!("client config: {e:?}"))?;
    let endpoint: EndpointDescription = (
        "opc.tcp://127.0.0.1:1/",
        "None",
        MessageSecurityMode::None,
        UserTokenPolicy::anonymous(),
    )
        .into();
    // This native session is intentionally never connected: a test that reaches
    // native dispatch would return Indeterminate, not the pre-dispatch typed error.
    let (session, event_loop) =
        client.connect_to_endpoint_directly(endpoint, IdentityToken::Anonymous)?;
    drop(event_loop);
    namespaces(&session, false)?;
    Ok(session)
}

#[test]
fn aliases_and_reindexed_namespaces_share_the_same_physical_binding() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let session = session(dir.path())?;
    let handle = handle();
    handle.attach_session(session.clone());
    let device = device();
    let first = point("nsu=urn:physical-A;s=output")?;
    let mut alias = first.clone();
    alias.id = 30;
    alias.key = "other-key".into();
    let authority = "11111111-2222-4333-8444-555555555555".parse()?;
    let value = NGValue::Int32(12);
    let binding = handle.resolve_control_binding(
        authority,
        ControlBindingRequest::Point {
            device: &device,
            point: &first,
            value: &value,
        },
    )?;
    assert_eq!(
        binding,
        handle.resolve_control_binding(
            authority,
            ControlBindingRequest::Point {
                device: &device,
                point: &alias,
                value: &value
            }
        )?
    );
    namespaces(&session, true)?;
    assert_eq!(
        binding,
        handle.resolve_control_binding(
            authority,
            ControlBindingRequest::Point {
                device: &device,
                point: &first,
                value: &value
            }
        )?
    );
    let writes = handle.prepare_writes(
        &session,
        ControlBindingRequest::Point {
            device: &device,
            point: &first,
            value: &value,
        },
    )?;
    assert_eq!(writes[0].request.node_id.namespace, 3);
    let different = point("nsu=urn:physical-B;s=output")?;
    assert_ne!(
        binding,
        handle.resolve_control_binding(
            authority,
            ControlBindingRequest::Point {
                device: &device,
                point: &different,
                value: &value
            }
        )?
    );
    let missing = point("nsu=urn:unavailable;s=output")?;
    assert!(matches!(
        handle.resolve_control_binding(
            authority,
            ControlBindingRequest::Point {
                device: &device,
                point: &missing,
                value: &value
            }
        ),
        Err(DriverError::ConfigurationError(_))
    ));
    Ok(())
}

enum GrantEffect {
    EvidenceFull,
    Allow,
    Reindex,
    Reject,
    Cancel(CancellationToken),
}

struct DispatchProbe {
    effect: GrantEffect,
    session: SharedDecoded<Session>,
    dispatch_calls: AtomicUsize,
}
#[async_trait]
impl ControlProgress for DispatchProbe {
    async fn validate_completion_evidence(&self, evidence: Value) -> DriverResult<()> {
        assert_eq!(self.dispatch_calls.load(Ordering::SeqCst), 0);
        let maximum = if matches!(self.effect, GrantEffect::EvidenceFull) {
            32
        } else {
            16_384
        };
        if serde_json::to_vec(&evidence)
            .map_err(|e| DriverError::ValidationError(e.to_string()))?
            .len()
            > maximum
        {
            return Err(DriverError::ResourceExhausted {
                resource: "control audit budget".into(),
            });
        }
        Ok(())
    }
    async fn record_dispatch(&self, _: ControlSendPhase) -> DriverResult<()> {
        self.dispatch_calls.fetch_add(1, Ordering::SeqCst);
        match &self.effect {
            GrantEffect::EvidenceFull => panic!("grant after failed preflight"),
            GrantEffect::Allow => Ok(()),
            GrantEffect::Reindex => namespaces(&self.session, true),
            GrantEffect::Reject => Err(DriverError::ValidationError(
                "host denied the dispatch grant".into(),
            )),
            GrantEffect::Cancel(cancel) => {
                cancel.cancel();
                Ok(())
            }
        }
    }
    async fn record_selected(&self, _: Value) -> DriverResult<()> {
        Err(DriverError::InvalidStateError("unexpected select".into()))
    }
    async fn record_awaiting_termination(&self, _: Value) -> DriverResult<()> {
        Err(DriverError::InvalidStateError(
            "unexpected enhanced acceptance".into(),
        ))
    }
    async fn record_termination(&self, _: ProtocolCompletion, _: Value) -> DriverResult<()> {
        Err(DriverError::InvalidStateError(
            "unexpected termination".into(),
        ))
    }
    async fn record_release_pending(&self, _: ControlOutcome) -> DriverResult<()> {
        Err(DriverError::InvalidStateError(
            "unexpected retained selection".into(),
        ))
    }
    async fn record_selection_released(&self, _: Value) -> DriverResult<()> {
        Err(DriverError::InvalidStateError(
            "unexpected selection release".into(),
        ))
    }

    async fn record_selection_cancelled(&self, evidence: Value) -> DriverResult<()> {
        drop(evidence);
        Err(DriverError::InvalidStateError(
            "unexpected selection cancellation".into(),
        ))
    }
}

fn control_context(
    writes: &[ResolvedWrite],
    progress: Arc<dyn ControlProgress>,
    cancellation: CancellationToken,
) -> AnyhowResult<ControlContext> {
    // This standalone fixture owns its receiving domain; it is not a host identity witness.
    let fixture_original = SdkBudget::try_new(1024 * 1024)?;
    let receiving = Shared::try_new(&fixture_original, || {
        DataLease::from(ByteLease::new(fixture_original.clone()))
    })?;
    Ok(ControlContext::new(
        ControlIdentity {
            operation_id: "11111111-2222-4333-8444-555555555555".parse()?,
            principal: "test".into(),
            scope: "test".into(),
            idempotency_key: "one".parse().expect("fixture key"),
        },
        ControlTarget {
            channel_id: 1i32.try_into().expect("valid fixture channel_id"),
            device_id: 2i32.try_into().expect("valid fixture device_id"),
            binding: OpcUaHandle::binding_for_writes(
                "11111111-2222-4333-8444-555555555555".parse()?,
                writes,
            )?,
            authority_binding_revision: 1u64
                .try_into()
                .expect("valid fixture authority_binding_revision"),
            configuration_revision: 1u64
                .try_into()
                .expect("valid fixture configuration_revision"),
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
        },
        Instant::now() + Duration::from_secs(2),
        cancellation,
        progress,
        receiving,
    ))
}

#[tokio::test]
async fn refused_write_evidence_never_requests_permission_or_reaches_the_wire() -> AnyhowResult<()>
{
    let peer = ControlPeer::connect().await?;
    let session = peer.session.clone();
    let handle = handle();
    handle.attach_session(session.clone());
    let writes = handle.prepare_writes(
        &session,
        ControlBindingRequest::Point {
            device: &device(),
            point: &point("nsu=urn:physical-A;s=output")?,
            value: &NGValue::Int32(12),
        },
    )?;
    let progress = Arc::new(DispatchProbe {
        session: session.clone(),
        effect: GrantEffect::EvidenceFull,
        dispatch_calls: AtomicUsize::new(0),
    });
    let context = control_context(
        &writes,
        Arc::clone(&progress) as Arc<dyn ControlProgress>,
        CancellationToken::new(),
    )?;
    assert!(matches!(
        handle
            .dispatch_writes(session, writes, context, ControlSendPhase::ParameterWrite)
            .await,
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert_eq!(progress.dispatch_calls.load(Ordering::SeqCst), 0);
    assert_eq!(peer.writes.load(Ordering::SeqCst), 0);
    peer.stop().await
}

#[tokio::test]
async fn namespace_change_during_host_grant_is_rejected_before_native_dispatch() -> AnyhowResult<()>
{
    let peer = ControlPeer::connect().await?;
    let session = peer.session.clone();
    let handle = handle();
    handle.attach_session(session.clone());
    let device = device();
    let point = point("nsu=urn:physical-A;s=output")?;
    let value = NGValue::Int32(12);
    let writes = handle.prepare_writes(
        &session,
        ControlBindingRequest::Point {
            device: &device,
            point: &point,
            value: &value,
        },
    )?;
    let progress = Arc::new(DispatchProbe {
        effect: GrantEffect::Reindex,
        session: session.clone(),
        dispatch_calls: AtomicUsize::new(0),
    });
    let context = control_context(
        &writes,
        Arc::clone(&progress) as Arc<dyn ControlProgress>,
        CancellationToken::new(),
    )?;
    assert!(
        matches!(handle.dispatch_writes(session, writes, context, ControlSendPhase::ParameterWrite).await,
        Ok(ControlOutcome::NotSent { reason, evidence }) if reason.contains("namespace mapping changed") && evidence["nativeSubmission"] == "preparedNotEnqueued")
    );
    assert_eq!(progress.dispatch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(peer.writes.load(Ordering::SeqCst), 0);
    peer.stop().await
}

#[tokio::test]
async fn saturated_native_admission_rejects_before_host_grant_and_recovers_real_writes(
) -> AnyhowResult<()> {
    let peer = ControlPeer::connect().await?;
    let session = peer.session.clone();
    let handle = handle();
    handle.attach_session(session.clone());
    let device = device();
    let point = point("nsu=urn:physical-A;s=output")?;
    let value = NGValue::Int32(12);
    let progress = Arc::new(DispatchProbe {
        effect: GrantEffect::Allow,
        session: session.clone(),
        dispatch_calls: AtomicUsize::new(0),
    });
    let mut owners = Vec::new();
    for _ in 0..RequestSend::DEFAULT_SERVICE_LIMIT.get() {
        owners.push(
            Write::new(&session)
                .node(WriteValue::value_attr(
                    NodeId::new(2, "output"),
                    Variant::Int32(99),
                ))
                .deadline(Instant::now() + Duration::from_secs(5))
                .prepare(session.channel())
                .await?,
        );
    }
    let writes = handle.prepare_writes(
        &session,
        ControlBindingRequest::Point {
            device: &device,
            point: &point,
            value: &value,
        },
    )?;
    let context = control_context(
        &writes,
        Arc::clone(&progress) as Arc<dyn ControlProgress>,
        CancellationToken::new(),
    )?;
    assert!(matches!(
        handle
            .dispatch_writes(
                session.clone(),
                writes,
                context,
                ControlSendPhase::ParameterWrite
            )
            .await,
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert_eq!(
        progress.dispatch_calls.load(Ordering::SeqCst),
        0,
        "local admission entered the SDK dispatch gate"
    );
    assert_eq!(
        peer.writes.load(Ordering::SeqCst),
        0,
        "unsent owners reached the native peer"
    );
    drop(owners);
    let writes = handle.prepare_writes(
        &session,
        ControlBindingRequest::Point {
            device: &device,
            point: &point,
            value: &value,
        },
    )?;
    let context = control_context(
        &writes,
        Arc::clone(&progress) as Arc<dyn ControlProgress>,
        CancellationToken::new(),
    )?;
    assert!(matches!(
        handle
            .dispatch_writes(
                session.clone(),
                writes,
                context,
                ControlSendPhase::ParameterWrite
            )
            .await?,
        ControlOutcome::ServiceAccepted { .. }
    ));
    assert_eq!(progress.dispatch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(peer.writes.load(Ordering::SeqCst), 1);
    let response = Read::new(&session)
        .node(NodeId::new(2, "output").into())
        .deadline(Instant::now() + Duration::from_secs(2))
        .send(session.channel())
        .await?;
    assert_eq!(
        response
            .results
            .as_ref()
            .and_then(|values| values.first())
            .and_then(|value| value.value.as_ref()),
        Some(&Variant::Int32(12))
    );
    peer.stop().await
}

#[tokio::test]
async fn denied_or_cancelled_host_permission_never_submits_the_prepared_native_write(
) -> AnyhowResult<()> {
    for cancelled in [false, true] {
        let peer = ControlPeer::connect().await?;
        let session = peer.session.clone();
        let handle = handle();
        handle.attach_session(session.clone());
        let device = device();
        let point = point("nsu=urn:physical-A;s=output")?;
        let value = NGValue::Int32(12);
        let token = CancellationToken::new();
        let progress = Arc::new(DispatchProbe {
            session: session.clone(),
            dispatch_calls: AtomicUsize::new(0),
            effect: if cancelled {
                GrantEffect::Cancel(token.clone())
            } else {
                GrantEffect::Reject
            },
        });
        let writes = handle.prepare_writes(
            &session,
            ControlBindingRequest::Point {
                device: &device,
                point: &point,
                value: &value,
            },
        )?;
        let context = control_context(
            &writes,
            Arc::clone(&progress) as Arc<dyn ControlProgress>,
            token,
        )?;
        let outcome = handle
            .dispatch_writes(
                session.clone(),
                writes,
                context,
                ControlSendPhase::ParameterWrite,
            )
            .await?;
        assert!(
            matches!(outcome, ControlOutcome::NotSent { evidence, .. } if evidence["nativeSubmission"] == "preparedNotEnqueued")
        );
        assert_eq!(progress.dispatch_calls.load(Ordering::SeqCst), 1);
        Read::new(&session)
            .node(NodeId::new(2, "output").into())
            .deadline(Instant::now() + Duration::from_secs(2))
            .send(session.channel())
            .await?;
        assert_eq!(peer.writes.load(Ordering::SeqCst), 0);
        peer.stop().await?;
    }
    Ok(())
}

#[test]
fn ordinary_service_budget_covers_the_declared_read_window_and_keepalive() -> AnyhowResult<()> {
    for reads in [1_usize, 4, 64] {
        let mut configuration = handle().inner.config.clone();
        configuration.max_concurrent_reads = reads;
        configuration.max_pending_service_requests =
            NonZeroUsize::new(reads).ok_or_else(|| anyhow::anyhow!("nonzero read window"))?;
        assert!(
            matches!(
                configuration.validate(),
                Err(DriverError::ConfigurationError(_))
            ),
            "declared Read concurrency leaves no Session KeepAlive capacity"
        );
        configuration.max_pending_service_requests =
            NonZeroUsize::new(reads + 1).ok_or_else(|| anyhow::anyhow!("nonzero service limit"))?;
        configuration.validate()?;
    }
    Ok(())
}

#[test]
fn delayed_native_loop_cleanup_cannot_detach_the_new_attempt_session() -> AnyhowResult<()> {
    let first_path = tempfile::tempdir()?;
    let next_path = tempfile::tempdir()?;
    let first = session(first_path.path())?;
    let next = session(next_path.path())?;
    let handle = handle();
    handle.attach_session(first.clone());
    handle.attach_session(next.clone());
    assert!(!handle.detach_session(&first));
    assert!(SharedDecoded::ptr_eq(&handle.load_session()?, &next));
    assert!(handle.detach_session(&next));
    assert!(handle.load_session().is_err());
    assert!(!handle.detach_session(&next));
    Ok(())
}

#[test]
fn session_capabilities_track_attach_chunk_reduction_and_detach() -> AnyhowResult<()> {
    let first_path = tempfile::tempdir()?;
    let next_path = tempfile::tempdir()?;
    let first = session(first_path.path())?;
    let next = session(next_path.path())?;
    let handle = handle();
    assert!(handle.session_capabilities().is_none());

    handle.attach_session(first.clone());
    let initial = handle
        .session_capabilities()
        .ok_or_else(|| anyhow::anyhow!("capabilities missing after attach"))?;
    assert!(initial.namespace_version >= 1);

    handle.set_read_chunk_size(64);
    let configured = handle
        .session_capabilities()
        .ok_or_else(|| anyhow::anyhow!("capabilities missing after chunk probe"))?;
    assert_eq!(configured.max_items_per_request, 64);
    assert!(configured.version.get() > initial.version.get());

    handle.reduce_read_chunk_size(16);
    let reduced = handle
        .session_capabilities()
        .ok_or_else(|| anyhow::anyhow!("capabilities missing after adaptive reduction"))?;
    assert_eq!(reduced.max_items_per_request, 16);
    assert!(reduced.version.get() > configured.version.get());

    handle.attach_session(next.clone());
    let reconnected = handle
        .session_capabilities()
        .ok_or_else(|| anyhow::anyhow!("capabilities missing after reconnect"))?;
    assert!(reconnected.namespace_version > reduced.namespace_version);
    assert!(reconnected.version.get() > reduced.version.get());

    assert!(handle.detach_session(&next));
    assert!(handle.session_capabilities().is_none());
    Ok(())
}
