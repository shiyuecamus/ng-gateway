use crate::{
    association::{self, Link, Purpose, RequestDeadlines, WriteStep},
    config::{
        config_error, ChannelConfig, ControlPointConfig, Limits, MmsConfig, MmsReference,
        ParameterWritePointConfig, PathStep, PointConfig, ReadPointConfig, ReportKind,
        ReportMember, ReportPoint, ReportSource, ReservationPolicy, SboClass, Transport,
    },
    connector::MmsConnector,
    converter::Iec61850Converter,
    gi_owner::GiOwner,
    handle::{unconfirmed, ControlJob, Live, MmsCatalog, MmsHandle},
    mapping::{self, Mapping, MemberType, ScalarCodec},
    metadata,
    model::{ControlPoint, Device, MmsChannel, Point},
    report_health::Owner,
    report_owner::{self, EarlyReports, ReportActivation},
    report_projection::{ReportProjection, StagedFields},
    report_stream::{
        self, ActiveSource, Context as ReportStreamContext, Incoming, Policy as ReportStreamPolicy,
    },
    session::{self, ReportOwnerEpoch},
};
use anyhow::{anyhow, Context, Error as AnyhowError, Result as AnyhowResult};
use bytes::Bytes;
use chrono::Utc;
use data::{AccessResult, Limits as DataLimits};
use mms::{Limits as MmsLimits, ObjectName, Pdu, Reject, Request, Response, VariableAccess};
use mpsc::Receiver;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{binding::PhysicalAuthorityId, phase::ControlSendPhase},
    generation::{ActivationGeneration, ConfigEpoch, SessionEpoch, SessionGeneration},
    sample::{Freshness, PointSample, QualityValidity, SampleUpdateKind},
    value::{binary::BinaryValue, data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
    collection::{plan::CollectionPlan, CollectionContext, CollectionIdentity, CollectionOutcome},
    control::{
        self as sdk_control, ControlBindingRequest, ControlContext, ControlIdentity,
        ControlOutcome, ControlProgress, ControlTarget, ProtocolCompletion,
    },
    error::{DriverError, DriverResult},
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        SourceTimeUpdate, TimedIngressReceipt,
    },
    installation::InstallationRoot,
    northward::NorthwardData,
    retry::RetryPolicy,
    revocation,
    southward::{
        model::{ChannelModel, ConnectionPolicy, DeviceModel, PointModel, SouthwardInitContext},
        supervised::SouthwardHandle,
        transport::{
            ethernet::EthernetCaptureRegistry, noop::NoopSouthwardTransportMeter,
            stream::MeteredStream,
        },
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        CollectItem, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::{
        converter::SouthwardModelConverter,
        observer::NoopObserverFactory,
        protocol::Connector,
        r#loop::{SupervisorHandle, SupervisorLoop, SupervisorParams},
        state::{ConnectionState, FailureKind, Phase},
    },
    transform::Transform,
    ui_schema::{Node, UiDataType},
};
use presentation_wire::{Limits as PresentationWireLimits, Ppdu, Service, UserData};
use report::{
    activation::{Action, Activation, Policy},
    binding::{Binding, Issue},
    order::{Decision, Disposition},
    rcb::{Kind, Layout},
    Limits as ReportLimits, Reason,
};
use serde_json::Value;
use session_wire::{DecodeBudget as SessionWireDecodeBudget, Limits as SessionWireLimits, Spdu};

use ng_proto_iec61850::{
    asn1::{BitStringValue, DecodeBudget, EmbeddedValue},
    ber::{BitString, Class, EncodeLimits, LengthForm, Tag, Writer},
    error::ProtocolError,
    mms::{
        codec::{
            self as mms, Limits as CodecLimits, Pdu as CodecPdu, Response as CodecResponse,
            TypeComponent, TypeSpecification, VariableDefinition, WriteResult,
        },
        control::{self, ControlReport},
        data::{self, AccessError, Data},
        model::{Shape, Step},
        owner::{ReceiveOutcome, UnconfirmedFrame},
        report::{self, activation::Phase as ActivationPhase, baseline::State},
    },
    presentation::codec as presentation_wire,
    session::codec as session_wire,
    transport::{Reassembler, Tpdu, TransportLimits},
};
use socket2::SockRef;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, VecDeque},
    env, future,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    mem,
    net::SocketAddr,
    process::{self, Command},
    ptr,
    result::Result as GenericResult,
    slice, str as std_str,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{self, AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot, Notify, Semaphore},
    task::{JoinHandle, JoinSet},
    time::{self, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const GENERATION: IngressGeneration = IngressGeneration {
    config_epoch: ConfigEpoch::from_raw(7).expect("nonzero test epoch"),
    session_epoch: SessionEpoch::from_raw(9).expect("nonzero test epoch"),
};

#[path = "control_peer.rs"]
mod control_peer_tests;
#[path = "query.rs"]
mod query_tests;
#[path = "report_material.rs"]
mod report_material_tests;

#[test]
fn unconfirmed_mms_diagnostics_fit_the_escaped_control_budget() -> AnyhowResult<()> {
    for raw in [
        "unknown".to_owned(),
        "\0".repeat(1024),
        "界🛰\"\\".repeat(1024),
    ] {
        let outcome = unconfirmed(format_args!("MMS: {raw}"));
        let ControlOutcome::SentWithoutConfirmation { reason } = outcome else {
            return Err(anyhow!("missing confirmation must preserve uncertainty"));
        };
        assert!(format!("MMS: {raw}").starts_with(&reason));
        assert!(reason.starts_with("MMS: "));
        assert!(serde_json::to_vec(&reason)?.len() <= sdk_control::DIAGNOSTIC_BYTES + 2);
        if raw == "unknown" {
            assert_eq!(reason, "MMS: unknown");
        }
    }
    Ok(())
}

fn closed_control_queue() -> Receiver<ControlJob> {
    let (sender, receiver) = mpsc::channel(1);
    drop(sender);
    receiver
}
#[derive(Debug, Default)]
struct Ingress {
    accepted: Mutex<Vec<Arc<NorthwardData>>>,
    patches: Mutex<Vec<PointPatch>>,
    reject_after_first_baseline: AtomicBool,
    changed: Notify,
}

#[derive(Default)]
struct ParameterProgress {
    grants: AtomicUsize,
    deny: AtomicBool,
}

#[derive(Default)]
struct CoProgress {
    phases: Mutex<Vec<ControlSendPhase>>,
    selected: AtomicUsize,
    accepted: AtomicUsize,
    acceptance_delay_ms: AtomicUsize,
    terminated: Mutex<Vec<bool>>,
    retained: Mutex<Vec<ControlOutcome>>,
    released: AtomicUsize,
    release_delay_ms: AtomicUsize,
    cancelled: AtomicUsize,
    deny: AtomicBool,
    deny_operate_once: AtomicBool,
}

#[async_trait::async_trait]
impl ControlProgress for CoProgress {
    async fn validate_completion_evidence(&self, bound: Value) -> DriverResult<()> {
        let size = serde_json::to_vec(&bound)
            .map_err(|e| DriverError::ValidationError(e.to_string()))?
            .len();
        if size > 16 * 1024 - 512 || !bound["driverCompletion"]["evidence"].is_object() {
            return Err(DriverError::ValidationError(
                "invalid IEC audit envelope".into(),
            ));
        }
        Ok(())
    }
    async fn record_dispatch(&self, phase: ControlSendPhase) -> DriverResult<()> {
        if self.deny.load(Ordering::Acquire) {
            return Err(DriverError::InvalidStateError(
                "control fixture denied the durable phase".into(),
            ));
        }
        if phase == ControlSendPhase::Operate
            && self.deny_operate_once.swap(false, Ordering::AcqRel)
        {
            return Err(DriverError::InvalidStateError(
                "fixture refused the Operate phase after selection".into(),
            ));
        }
        self.phases
            .lock()
            .map_err(|_| DriverError::InvalidStateError("control phase audit poisoned".into()))?
            .push(phase);
        Ok(())
    }

    async fn record_selected(&self, evidence: Value) -> DriverResult<()> {
        if evidence.is_null() {
            return Err(DriverError::ValidationError(
                "selection has no protocol evidence".into(),
            ));
        }
        self.selected.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    async fn record_awaiting_termination(&self, evidence: Value) -> DriverResult<()> {
        if evidence.is_null() {
            return Err(DriverError::ValidationError(
                "service acceptance has no protocol evidence".into(),
            ));
        }
        let delay = self.acceptance_delay_ms.load(Ordering::Acquire);
        if delay != 0 {
            time::sleep(Duration::from_millis(delay as u64)).await;
        }
        self.accepted.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    async fn record_termination(
        &self,
        succeeded: ProtocolCompletion,
        evidence: Value,
    ) -> DriverResult<()> {
        if evidence.is_null() {
            return Err(DriverError::ValidationError(
                "termination has no protocol evidence".into(),
            ));
        }
        self.terminated
            .lock()
            .map_err(|_| DriverError::InvalidStateError("termination audit poisoned".into()))?
            .push(succeeded == ProtocolCompletion::Succeeded);
        Ok(())
    }

    async fn record_release_pending(&self, outcome: ControlOutcome) -> DriverResult<()> {
        self.retained
            .lock()
            .map_err(|_| DriverError::InvalidStateError("retained result audit poisoned".into()))?
            .push(outcome);
        Ok(())
    }

    async fn record_selection_released(&self, evidence: Value) -> DriverResult<()> {
        if evidence.is_null() {
            return Err(DriverError::ValidationError(
                "release has no correlated Cancel response".into(),
            ));
        }
        let delay = self.release_delay_ms.load(Ordering::Acquire);
        if delay != 0 {
            time::sleep(Duration::from_millis(delay as u64)).await;
        }
        self.released.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    async fn record_selection_cancelled(&self, evidence: Value) -> DriverResult<()> {
        if evidence.is_null() {
            return Err(DriverError::ValidationError(
                "Cancel has no correlated response".into(),
            ));
        }
        self.cancelled.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

#[async_trait::async_trait]
impl ControlProgress for ParameterProgress {
    async fn validate_completion_evidence(&self, bound: Value) -> DriverResult<()> {
        let size = serde_json::to_vec(&bound)
            .map_err(|e| DriverError::ValidationError(e.to_string()))?
            .len();
        if size > 16 * 1024 - 512 || !bound["driverCompletion"]["evidence"].is_object() {
            return Err(DriverError::ValidationError(
                "invalid IEC audit envelope".into(),
            ));
        }
        Ok(())
    }
    async fn record_dispatch(&self, phase: ControlSendPhase) -> DriverResult<()> {
        if phase != ControlSendPhase::ParameterWrite || self.deny.load(Ordering::Acquire) {
            return Err(DriverError::InvalidStateError(
                "parameter fixture denied the durable phase".into(),
            ));
        }
        self.grants.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    async fn record_selected(&self, evidence: Value) -> DriverResult<()> {
        drop(evidence);
        Err(DriverError::InvalidStateError(
            "parameter Write cannot select a control object".into(),
        ))
    }

    async fn record_awaiting_termination(&self, evidence: Value) -> DriverResult<()> {
        drop(evidence);
        Err(DriverError::InvalidStateError(
            "parameter Write has no CommandTermination".into(),
        ))
    }

    async fn record_termination(
        &self,
        succeeded: ProtocolCompletion,
        evidence: Value,
    ) -> DriverResult<()> {
        drop((succeeded, evidence));
        Err(DriverError::InvalidStateError(
            "parameter Write has no CommandTermination".into(),
        ))
    }

    async fn record_release_pending(&self, outcome: ControlOutcome) -> DriverResult<()> {
        drop(outcome);
        Err(DriverError::InvalidStateError(
            "parameter Write has no selected control to release".into(),
        ))
    }

    async fn record_selection_released(&self, evidence: Value) -> DriverResult<()> {
        drop(evidence);
        Err(DriverError::InvalidStateError(
            "parameter Write has no Cancel response".into(),
        ))
    }

    async fn record_selection_cancelled(&self, evidence: Value) -> DriverResult<()> {
        drop(evidence);
        Err(DriverError::InvalidStateError(
            "parameter Write cannot cancel a selection".into(),
        ))
    }
}
impl SampleIngress for Ingress {
    fn retire_generation(&self, _: IngressGeneration) -> AnyhowResult<(), IngressError> {
        // This observation-only fixture has no authoritative withdrawal owner.
        Err(IngressError::RetirementUnconfirmed)
    }

    fn generation(&self) -> GenericResult<IngressGeneration, IngressError> {
        Ok(GENERATION)
    }
    fn accept(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
    ) -> GenericResult<IngressReceipt, IngressError> {
        if generation != GENERATION {
            return Err(IngressError::ObsoleteGeneration);
        }
        let count = data.iter().map(|item| samples(item).len()).sum();
        let mut accepted = self
            .accepted
            .lock()
            .map_err(|_| IngressError::Unavailable)?;
        // This ingress fixture accepts complete observation batches only.
        let received = data
            .iter()
            .map(|envelope| match envelope {
                NorthwardData::Telemetry(value) => {
                    Ok(Arc::new(NorthwardData::Telemetry(value.clone())))
                }
                NorthwardData::Attributes(value) => {
                    Ok(Arc::new(NorthwardData::Attributes(value.clone())))
                }
                _ => Err(IngressError::UnsupportedEnvelope),
            })
            .collect::<GenericResult<Vec<_>, _>>()?;
        accepted.extend(received);
        drop(accepted);
        self.changed.notify_one();
        Ok(IngressReceipt {
            accepted_samples: count,
            changed_samples: count,
        })
    }
    fn accept_before(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Instant,
    ) -> GenericResult<TimedIngressReceipt, IngressError> {
        if generation != GENERATION {
            return Err(IngressError::ObsoleteGeneration);
        }
        let mut accepted = self
            .accepted
            .lock()
            .map_err(|_| IngressError::Unavailable)?;
        let admitted_at = Instant::now();
        if admitted_at >= deadline {
            return Err(IngressError::AdmissionExpired);
        }
        if self.reject_after_first_baseline.load(Ordering::Acquire) && !accepted.is_empty() {
            return Err(IngressError::Unavailable);
        }
        let count = data.iter().map(|item| samples(item).len()).sum();
        // Keep the complete observation payloads and their original sample times.
        let received = data
            .iter()
            .map(|envelope| match envelope {
                NorthwardData::Telemetry(value) => {
                    Ok(Arc::new(NorthwardData::Telemetry(value.clone())))
                }
                NorthwardData::Attributes(value) => {
                    Ok(Arc::new(NorthwardData::Attributes(value.clone())))
                }
                _ => Err(IngressError::UnsupportedEnvelope),
            })
            .collect::<GenericResult<Vec<_>, _>>()?;
        accepted.extend(received);
        drop(accepted);
        self.changed.notify_one();
        Ok(TimedIngressReceipt {
            receipt: IngressReceipt {
                accepted_samples: count,
                changed_samples: count,
            },
            admitted_no_later_than: admitted_at,
        })
    }
    fn accept_with_work(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
        _work: &mut IngressWork,
    ) -> AnyhowResult<TimedIngressReceipt, IngressError> {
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
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> GenericResult<IngressReceipt, IngressError> {
        if generation != GENERATION {
            return Err(IngressError::ObsoleteGeneration);
        }
        self.patches
            .lock()
            .map_err(|_| IngressError::Unavailable)?
            .extend_from_slice(patches);
        self.changed.notify_one();
        Ok(IngressReceipt {
            accepted_samples: patches.len(),
            changed_samples: patches.len(),
        })
    }
}
fn samples(data: &NorthwardData) -> &[PointSample] {
    match data {
        NorthwardData::Telemetry(data) => &data.values,
        NorthwardData::Attributes(data) => &data.client_attributes,
        _ => &[],
    }
}
fn configuration(port: u16) -> AnyhowResult<MmsConfig> {
    Ok(serde_json::from_value(
        serde_json::json!({"transport":{"kind":"tcp","host":"127.0.0.1","port":port},"association":{"callingTransport":"0001","calledTransport":"0001","callingSession":"0001","calledSession":"0001","callingPresentation":"00000001","calledPresentation":"00000001"}}),
    )?)
}

/// The channel's protocol is explicit; a TCP shape never supplies a missing discriminant.
#[test]
fn channel_protocol_is_required_and_unknown_protocols_are_rejected() -> AnyhowResult<()> {
    let (context, _, _) = fixture(102, vec![point(3, DataType::Binary, false)?])?;
    let channel = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("MMS channel"))?;
    let mut model = ChannelModel {
        id: channel.id,
        name: channel.name.clone(),
        driver_id: channel.driver_id,
        collection_type: channel.collection_type,
        period: channel.period,
        report_type: channel.report_type,
        status: channel.status,
        connection_policy: channel.connection_policy.clone(),
        driver_config: serde_json::to_value(&channel.config)?,
    };
    assert!(
        Iec61850Converter
            .convert_runtime_channel(model.clone())
            .is_err(),
        "missing protocol must not be inferred from TCP fields"
    );
    model.driver_config["protocol"] = "mms".into();
    assert!(Iec61850Converter
        .convert_runtime_channel(model.clone())
        .is_ok());
    for protocol in ["", "MMS", "goose", "unsupported"] {
        model.driver_config["protocol"] = protocol.into();
        assert!(Iec61850Converter
            .convert_runtime_channel(model.clone())
            .is_err());
    }
    Ok(())
}

/// TLS has an explicit independent client identity, trust, revocation and version policy.
#[test]
fn tls_configuration_requires_complete_mutual_identity_and_revocation_material() -> AnyhowResult<()>
{
    let (context, _, _) = fixture(102, vec![point(3, DataType::Binary, false)?])?;
    let channel = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("MMS channel"))?;
    let reference = |path: &str| {
        serde_json::json!({
            "path":path,"sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        })
    };
    let mut model = ChannelModel {
        id: channel.id,
        name: channel.name.clone(),
        driver_id: channel.driver_id,
        collection_type: channel.collection_type,
        period: channel.period,
        report_type: channel.report_type,
        status: channel.status,
        connection_policy: channel.connection_policy.clone(),
        driver_config: serde_json::to_value(ChannelConfig::Mms(Box::new(channel.config.clone())))?,
    };
    model.driver_config["transport"] = serde_json::json!({
        "kind":"tls","host":"127.0.0.1","port":3782,"security":{
            "serverName":"ied.example.test",
            "clientCertificate":reference("/private/mms/client.pem"),
            "privateKey":reference("/private/mms/client-key.pem"),
            "trustAnchors":[reference("/private/mms/root.pem")],
            "revocationLists":[reference("/private/mms/root.crl")],
            "revocationIssuers":[reference("/private/mms/issuer.pem")],
            "versions":["tls13","tls12"],"materialCheckIntervalMs":1000,"materialTimeoutMs":1000
        }
    });
    let admission = Iec61850Converter.convert_runtime_channel(model.clone());
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        assert!(
            admission.is_ok(),
            "complete TLS references require an implemented platform permission boundary"
        );
    } else {
        let failure = admission
            .err()
            .ok_or_else(|| anyhow!("unsupported TLS permission platform was admitted"))?;
        assert!(failure.to_string().contains("ACL admission is unavailable"));
    }
    for field in [
        "serverName",
        "clientCertificate",
        "privateKey",
        "trustAnchors",
        "revocationLists",
        "revocationIssuers",
        "versions",
        "materialCheckIntervalMs",
        "materialTimeoutMs",
    ] {
        let mut incomplete = model.clone();
        incomplete.driver_config["transport"]["security"]
            .as_object_mut()
            .ok_or_else(|| anyhow!("TLS security object"))?
            .remove(field);
        assert!(
            Iec61850Converter
                .convert_runtime_channel(incomplete)
                .is_err(),
            "missing {field}"
        );
    }
    let mut insecure = model;
    insecure.driver_config["transport"]["security"]["insecureSkipVerify"] = true.into();
    assert!(Iec61850Converter.convert_runtime_channel(insecure).is_err());
    Ok(())
}

/// Acquisition comes only from the channel; delivery policy does not select MMS services.
#[test]
fn collection_type_is_the_only_acquisition_source_and_report_type_is_independent(
) -> AnyhowResult<()> {
    let (poll, _, _) = fixture(102, vec![point(3, DataType::Binary, false)?])?;
    let (report, _) = report_context(
        102,
        ReportKind::Buffered,
        ReservationPolicy::BrTimed { seconds: 60 },
    )?;
    for (context, expected) in [
        (poll, CollectionType::Collection),
        (report, CollectionType::Report),
    ] {
        let original = Arc::clone(&context.runtime_channel)
            .downcast_arc::<MmsChannel>()
            .map_err(|_| anyhow!("channel"))?;
        for report_type in [ReportType::Change, ReportType::Always] {
            let model = ChannelModel {
                id: original.id,
                name: original.name.clone(),
                driver_id: original.driver_id,
                collection_type: expected,
                period: original.period,
                report_type,
                status: original.status,
                connection_policy: original.connection_policy.clone(),
                driver_config: serde_json::to_value(ChannelConfig::Mms(Box::new(
                    original.config.clone(),
                )))?,
            };
            let converted = Iec61850Converter.convert_runtime_channel(model.clone())?;
            assert_eq!(converted.collection_type(), expected);
            assert_eq!(converted.report_type(), report_type);
            let mut legacy = model.clone();
            legacy.driver_config["mode"] = "poll".into();
            assert!(Iec61850Converter.convert_runtime_channel(legacy).is_err());
            let mut contradictory = model.clone();
            contradictory.collection_type = match expected {
                CollectionType::Collection => CollectionType::Report,
                CollectionType::Report => CollectionType::Collection,
            };
            assert!(Iec61850Converter
                .convert_runtime_channel(contradictory)
                .is_err());
            let mut period = model;
            period.period = match expected {
                CollectionType::Collection => None,
                CollectionType::Report => Some(1000),
            };
            assert!(Iec61850Converter.convert_runtime_channel(period).is_err());
        }
    }
    Ok(())
}
fn point(id: i32, typ: DataType, quality: bool) -> AnyhowResult<Arc<Point>> {
    let config = ReadPointConfig {
        object_reference: "SampleIEDDevice1/LLN0.Mod".into(),
        functional_constraint: "ST".into(),
        value_path: vec![PathStep::Component("q".into())],
        quality_path: quality.then(|| vec![PathStep::Component("q".into())]),
        time_path: quality.then(|| vec![PathStep::Component("t".into())]),
    };
    let root = config.validate()?;
    let source_id = config.source_id(&root)?;
    Ok(Arc::new(Point {
        writer: None,
        id,
        device_id: 2,
        name: format!("p{id}"),
        key: Arc::from(format!("p{id}")),
        kind: DataPointType::Telemetry,
        data_type: typ,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        config,
        root,
        source_id,
    }))
}

fn parameter_read_point() -> AnyhowResult<Arc<Point>> {
    let config = ReadPointConfig {
        object_reference: "SampleIEDDevice1/LLN0.Setpoint.setVal".into(),
        functional_constraint: "SP".into(),
        value_path: Vec::new(),
        quality_path: None,
        time_path: None,
    };
    let root = config.validate()?;
    let source_id = config.source_id(&root)?;
    Ok(Arc::new(Point {
        writer: None,
        id: 30,
        device_id: 2,
        name: "Setpoint observation".into(),
        key: Arc::from("setpoint-read"),
        kind: DataPointType::Telemetry,
        data_type: DataType::Int32,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        config,
        root,
        source_id,
    }))
}

fn parameter_write_point() -> AnyhowResult<Arc<dyn RuntimePoint>> {
    let config = PointConfig::ParameterWrite(ParameterWritePointConfig {
        object_reference: "SampleIEDDevice1/LLN0.Setpoint.setVal".into(),
        functional_constraint: "SP".into(),
    });
    Ok(Iec61850Converter.convert_runtime_point(PointModel {
        id: 31,
        device_id: 2,
        name: "Setpoint write".into(),
        key: "setpoint-write".into(),
        r#type: DataPointType::Attribute,
        data_type: DataType::Int32,
        access_mode: AccessMode::Write,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        driver_config: serde_json::to_value(config)?,
    })?)
}

fn control_point(id: i32, object_reference: String, model: u8) -> AnyhowResult<Arc<ControlPoint>> {
    let selected = matches!(model, 2 | 4);
    let enhanced = matches!(model, 3 | 4);
    let config = ControlPointConfig {
        object_reference,
        expected_control_model: model,
        origin_category: 3,
        origin_identifier_hex: "6e672d67617465776179".into(),
        synchronism_check: false,
        interlocking_check: false,
        test: false,
        sbo_class: selected.then_some(SboClass::OperateOnce),
        selection_timeout_ms: selected.then_some(2000),
        termination_timeout_ms: enhanced.then_some(5000),
    };
    let object = config.validate()?;
    Ok(Arc::new(ControlPoint {
        id,
        device_id: 2,
        name: format!("control-{id}"),
        key: Arc::from(format!("control-{id}")),
        kind: DataPointType::Attribute,
        data_type: DataType::Boolean,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        config,
        object,
    }))
}

#[test]
fn control_catalog_binds_four_models_without_polling_or_aliasing_co_objects() -> AnyhowResult<()> {
    let (mut context, _, _) = fixture(102, vec![point(3, DataType::Binary, false)?])?;
    let channel = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("IEC channel"))?;
    let configured = context
        .points_by_device
        .get_mut(&2)
        .context("IEC control device")?;
    for model in 1..=4 {
        configured.push(control_point(
            40 + i32::from(model),
            format!("SampleIEDDevice1/GGIO1.SPCSO{model}"),
            model,
        )? as Arc<dyn RuntimePoint>);
    }
    let catalog = MmsCatalog::new(&context, &channel)?;
    assert_eq!(catalog.points.len(), 1);
    assert_eq!(catalog.roots.len(), 1);
    assert_eq!(catalog.controls.len(), 4);

    context
        .points_by_device
        .get_mut(&2)
        .context("IEC control device")?
        .push(control_point(
            45,
            "SampleIEDDevice1/GGIO1.SPCSO1".into(),
            1,
        )?);
    assert!(MmsCatalog::new(&context, &channel).is_err());
    context
        .points_by_device
        .get_mut(&2)
        .context("IEC control device")?
        .pop();
    context
        .points_by_device
        .get_mut(&2)
        .context("IEC control device")?
        .push(control_point(46, "AnotherIED/GGIO1.SPCSO1".into(), 1)?);
    assert!(MmsCatalog::new(&context, &channel).is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 control server"]
async fn reference_peer_product_control_catalog_verifies_each_online_model() -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_CONTROL_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("control peer must be loopback"));
    }
    let (mut context, _, ingress) = fixture(address.port(), Vec::new())?;
    let device: Arc<dyn RuntimeDevice> = Arc::new(Device {
        id: 2,
        channel_id: 1,
        name: "control peer".into(),
        kind: "independent-ied".into(),
        logical_device: Arc::from("simpleIOGenericIO"),
        status: Status::Enabled,
    });
    context.devices = vec![Arc::clone(&device)];
    let controls = (1..=4)
        .map(|model| {
            control_point(
                40 + i32::from(model),
                format!("simpleIOGenericIO/GGIO1.SPCSO{model}"),
                model,
            )
            .map(|point| point as Arc<dyn RuntimePoint>)
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    context.points_by_device = HashMap::from([(2, controls.clone())]);
    let channel = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("control channel"))?;
    let catalog = Arc::new(MmsCatalog::new(&context, &channel)?);
    let handle = MmsHandle::new(channel, catalog, ingress, context.pending_ingress.clone());
    let (mut link, deadline) = report_link(address.port(), &handle).await?;
    let verified = session::verify(&mut link, &handle, deadline, &CancellationToken::new()).await?;
    assert_eq!(verified.controls.len(), 4);
    handle.live.store(Some(Arc::new(Live {
        generation: GENERATION,
        calling_window: 1,
        send_bound: 65536,
        receive_bound: 65536,
        tx: mpsc::channel(1).0,
        control_tx: mpsc::channel(1).0,
        controls: Arc::clone(&verified.controls),
        control_bytes: Arc::new(Semaphore::new(1024)),
        control_count: Arc::new(Semaphore::new(1)),
        cancel: CancellationToken::new(),
        quota: Arc::new(Semaphore::new(1)),
        result_bytes: Arc::new(Semaphore::new(1024)),
    })));
    let authority_id = PhysicalAuthorityId::try_from(Uuid::from_u128(7))?;
    for (index, point) in controls.iter().enumerate() {
        let value = NGValue::Boolean(true);
        let binding = handle.resolve_control_binding(
            authority_id,
            ControlBindingRequest::Point {
                device: device.as_ref(),
                point: point.as_ref(),
                value: &value,
            },
        )?;
        assert_eq!(binding.requires_termination, index >= 2);
        assert_eq!(binding.footprints.len(), 1);
    }

    let wrong = control_point(50, "simpleIOGenericIO/GGIO1.SPCSO1".into(), 2)?;
    let mut wrong_context = context;
    wrong_context.points_by_device = HashMap::from([(2, vec![wrong as Arc<dyn RuntimePoint>])]);
    let wrong_channel = Arc::clone(&wrong_context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("control channel"))?;
    let wrong_catalog = Arc::new(MmsCatalog::new(&wrong_context, &wrong_channel)?);
    let wrong_handle = MmsHandle::new(
        wrong_channel,
        wrong_catalog,
        Arc::clone(&wrong_context.ingress),
        wrong_context.pending_ingress.clone(),
    );
    let (mut wrong_link, deadline) = report_link(address.port(), &wrong_handle).await?;
    assert!(session::verify(
        &mut wrong_link,
        &wrong_handle,
        deadline,
        &CancellationToken::new(),
    )
    .await
    .is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 control server"]
async fn reference_peer_product_co_owner_executes_four_models_with_durable_phases(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_CONTROL_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("control peer must be loopback"));
    }
    let (mut context, _, _) = fixture(address.port(), Vec::new())?;
    let device: Arc<dyn RuntimeDevice> = Arc::new(Device {
        id: 2,
        channel_id: 1,
        name: "control peer".into(),
        kind: "independent-ied".into(),
        logical_device: Arc::from("simpleIOGenericIO"),
        status: Status::Enabled,
    });
    context.devices = vec![Arc::clone(&device)];
    let points = (1..=4)
        .map(|model| {
            control_point(
                40 + i32::from(model),
                format!("simpleIOGenericIO/GGIO1.SPCSO{model}"),
                model,
            )
            .map(|point| point as Arc<dyn RuntimePoint>)
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    context.points_by_device = HashMap::from([(2, points.clone())]);
    let (_, task, handle) = ready(context).await?;
    let result = async {
        for (index, point) in points.iter().enumerate() {
            let model = index + 1;
            let value = NGValue::Boolean(true);
            let progress = Arc::new(CoProgress::default());
            let authority = co_context(
                &handle,
                &device,
                point,
                &value,
                Arc::clone(&progress),
                Duration::from_secs(6),
            )?;
            let outcome = handle
                .write_point(Arc::clone(&device), Arc::clone(point), &value, authority)
                .await?;
            assert!(matches!(
                (model, outcome),
                (1 | 2, ControlOutcome::ServiceAccepted { .. })
                    | (3 | 4, ControlOutcome::ProtocolSucceeded { .. })
            ));
            let phases = progress
                .phases
                .lock()
                .map_err(|_| anyhow!("phases poisoned"))?;
            assert_eq!(
                *phases,
                match model {
                    1 | 3 => vec![ControlSendPhase::Operate],
                    2 => vec![ControlSendPhase::Select, ControlSendPhase::Operate],
                    4 => vec![ControlSendPhase::SelectWithValue, ControlSendPhase::Operate],
                    _ => return Err(anyhow!("control fixture has another model")),
                }
            );
            assert_eq!(
                progress.selected.load(Ordering::Acquire),
                usize::from(model % 2 == 0)
            );
            assert_eq!(
                progress.accepted.load(Ordering::Acquire),
                usize::from(model >= 3)
            );
            assert_eq!(
                *progress
                    .terminated
                    .lock()
                    .map_err(|_| anyhow!("termination poisoned"))?,
                if model >= 3 { vec![true] } else { Vec::new() }
            );
        }
        for (point, enhanced) in [(&points[2], false), (&points[3], true)] {
            let value = NGValue::Boolean(false);
            let progress = Arc::new(CoProgress::default());
            let authority = co_context(
                &handle,
                &device,
                point,
                &value,
                Arc::clone(&progress),
                Duration::from_secs(6),
            )?;
            let outcome = handle
                .write_point(Arc::clone(&device), Arc::clone(point), &value, authority)
                .await?;
            assert!(matches!(outcome, ControlOutcome::ProtocolRejected { .. }));
            assert_eq!(
                *progress
                    .terminated
                    .lock()
                    .map_err(|_| anyhow!("termination poisoned"))?,
                if enhanced { vec![false] } else { Vec::new() }
            );
        }
        for (point, selected_phase, enhanced) in [
            (&points[1], ControlSendPhase::Select, false),
            (&points[3], ControlSendPhase::SelectWithValue, true),
        ] {
            let value = NGValue::Boolean(true);
            let progress = Arc::new(CoProgress::default());
            progress.deny_operate_once.store(true, Ordering::Release);
            let authority = co_context(
                &handle,
                &device,
                point,
                &value,
                Arc::clone(&progress),
                Duration::from_secs(6),
            )?;
            let outcome = handle
                .write_point(Arc::clone(&device), Arc::clone(point), &value, authority)
                .await?;
            let ControlOutcome::SelectionCancelled { evidence } = outcome else {
                return Err(anyhow!("selected IEC control did not confirm Cancel"));
            };
            assert_eq!(evidence["service"], "CancelAccepted");
            assert!(evidence["cancelReason"].is_string());
            assert_eq!(
                *progress
                    .phases
                    .lock()
                    .map_err(|_| anyhow!("phases poisoned"))?,
                [selected_phase, ControlSendPhase::Cancel]
            );
            let retry_progress = Arc::new(CoProgress::default());
            let authority = co_context(
                &handle,
                &device,
                point,
                &value,
                Arc::clone(&retry_progress),
                Duration::from_secs(6),
            )?;
            let retry = handle
                .write_point(Arc::clone(&device), Arc::clone(point), &value, authority)
                .await?;
            assert!(matches!(
                (enhanced, retry),
                (false, ControlOutcome::ServiceAccepted { .. })
                    | (true, ControlOutcome::ProtocolSucceeded { .. })
            ));
        }
        let denied = Arc::new(CoProgress::default());
        denied.deny.store(true, Ordering::Release);
        let value = NGValue::Boolean(false);
        let authority = co_context(
            &handle,
            &device,
            &points[0],
            &value,
            Arc::clone(&denied),
            Duration::from_secs(6),
        )?;
        assert!(handle
            .write_point(
                Arc::clone(&device),
                Arc::clone(&points[0]),
                &value,
                authority,
            )
            .await
            .is_err());
        assert!(denied
            .phases
            .lock()
            .map_err(|_| anyhow!("phases poisoned"))?
            .is_empty());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 operate-many control peer"]
async fn reference_peer_product_operate_many_retains_result_until_cancel_releases_selection(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("operate-many peer must be loopback"));
    }
    let (mut context, _, _) = fixture(address.port(), Vec::new())?;
    let device: Arc<dyn RuntimeDevice> = Arc::new(Device {
        id: 2,
        channel_id: 1,
        name: "operate-many peer".into(),
        kind: "independent-ied".into(),
        logical_device: Arc::from("simpleIOGenericIO"),
        status: Status::Enabled,
    });
    context.devices = vec![Arc::clone(&device)];
    let points = [2u8, 4u8]
        .into_iter()
        .map(|model| -> AnyhowResult<Arc<dyn RuntimePoint>> {
            let mut point = control_point(
                40 + i32::from(model),
                format!("simpleIOGenericIO/GGIO1.SPCSO{model}"),
                model,
            )?;
            Arc::get_mut(&mut point)
                .context("unique operate-many fixture point")?
                .config
                .sbo_class = Some(SboClass::OperateMany);
            Ok(point)
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    context.points_by_device = HashMap::from([(2, points.clone())]);
    let (_, task, handle) = ready(context).await?;
    let result = async {
        for (index, writable) in points.iter().enumerate() {
            let enhanced = index == 1;
            for requested in [true, false, true] {
                let value = NGValue::Boolean(requested);
                let progress = Arc::new(CoProgress::default());
                let authority = co_context(
                    &handle,
                    &device,
                    writable,
                    &value,
                    Arc::clone(&progress),
                    Duration::from_secs(6),
                )?;
                assert!(authority.target().binding.requires_release);
                let outcome = handle
                    .write_point(Arc::clone(&device), Arc::clone(writable), &value, authority)
                    .await?;
                if enhanced {
                    if requested {
                        let ControlOutcome::ProtocolSucceeded { evidence, .. } = &outcome else {
                            return Err(anyhow!("enhanced Operate returned {outcome:?}"));
                        };
                        assert_eq!(evidence["selectionRelease"]["service"], "CancelAccepted");
                    } else {
                        let ControlOutcome::ProtocolRejected { evidence } = &outcome else {
                            return Err(anyhow!("negative termination returned {outcome:?}"));
                        };
                        assert_eq!(evidence["selectionRelease"]["service"], "CancelAccepted");
                    }
                } else {
                    // Normal security confirms the MMS service before the server's
                    // application callback finishes; a failed field action is not a
                    // correlated protocol rejection.
                    let ControlOutcome::ServiceAccepted {
                        response: Some(response),
                    } = &outcome
                    else {
                        return Err(anyhow!("normal Operate returned {outcome:?}"));
                    };
                    assert_eq!(response["selectionRelease"]["service"], "CancelAccepted");
                }
                assert_eq!(
                    *progress
                        .phases
                        .lock()
                        .map_err(|_| anyhow!("phases poisoned"))?,
                    [
                        if enhanced {
                            ControlSendPhase::SelectWithValue
                        } else {
                            ControlSendPhase::Select
                        },
                        ControlSendPhase::Operate,
                        ControlSendPhase::Cancel,
                    ]
                );
                assert_eq!(
                    progress
                        .retained
                        .lock()
                        .map_err(|_| anyhow!("retained poisoned"))?
                        .len(),
                    usize::from(!enhanced)
                );
                assert_eq!(progress.released.load(Ordering::Acquire), 1);
                assert_eq!(
                    *progress
                        .terminated
                        .lock()
                        .map_err(|_| anyhow!("termination poisoned"))?,
                    if enhanced {
                        vec![requested]
                    } else {
                        Vec::new()
                    }
                );
            }
        }
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

struct OperateManyFixture {
    context: SouthwardInitContext,
    device: Arc<dyn RuntimeDevice>,
    point: Arc<dyn RuntimePoint>,
}

fn operate_many_context(port: u16, evidence_grace_ms: u64) -> AnyhowResult<OperateManyFixture> {
    let (mut context, _, _) = fixture(port, Vec::new())?;
    let previous = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("operate-many channel type changed"))?;
    let mut config = previous.config.clone();
    config.limits.control_evidence_grace_ms = evidence_grace_ms;
    context.runtime_channel = Arc::new(MmsChannel {
        id: previous.id,
        name: previous.name.clone(),
        driver_id: previous.driver_id,
        collection_type: previous.collection_type,
        report_type: previous.report_type,
        period: previous.period,
        status: previous.status,
        connection_policy: previous.connection_policy.clone(),
        config,
    });
    let device: Arc<dyn RuntimeDevice> = Arc::new(Device {
        id: 2,
        channel_id: 1,
        name: "late Cancel IED".into(),
        kind: "independent-ied".into(),
        logical_device: Arc::from("simpleIOGenericIO"),
        status: Status::Enabled,
    });
    context.devices = vec![Arc::clone(&device)];
    let mut point = control_point(42, "simpleIOGenericIO/GGIO1.SPCSO2".into(), 2)?;
    Arc::get_mut(&mut point)
        .context("unique late Cancel control point")?
        .config
        .sbo_class = Some(SboClass::OperateMany);
    let point: Arc<dyn RuntimePoint> = point;
    context.points_by_device = HashMap::from([(2, vec![Arc::clone(&point)])]);
    Ok(OperateManyFixture {
        context,
        device,
        point,
    })
}

struct OperateManyPairFixture {
    context: SouthwardInitContext,
    device: Arc<dyn RuntimeDevice>,
    normal: Arc<dyn RuntimePoint>,
    enhanced: Arc<dyn RuntimePoint>,
}

fn operate_many_pair_context(
    port: u16,
    evidence_grace_ms: u64,
) -> AnyhowResult<OperateManyPairFixture> {
    let OperateManyFixture {
        mut context,
        device,
        point,
    } = operate_many_context(port, evidence_grace_ms)?;
    let mut enhanced = control_point(44, "simpleIOGenericIO/GGIO1.SPCSO4".into(), 4)?;
    Arc::get_mut(&mut enhanced)
        .context("unique concurrent control point")?
        .config
        .sbo_class = Some(SboClass::OperateMany);
    let enhanced: Arc<dyn RuntimePoint> = enhanced;
    context
        .points_by_device
        .get_mut(&2)
        .context("concurrent control device")?
        .push(Arc::clone(&enhanced));
    Ok(OperateManyPairFixture {
        context,
        device,
        normal: point,
        enhanced,
    })
}

struct DelayedResponseProxy {
    port: u16,
    armed: Arc<AtomicBool>,
    seen: Arc<Notify>,
    seen_count: Arc<AtomicUsize>,
    select_with_value_after_request: Arc<AtomicUsize>,
    health_reads_after_request: Arc<AtomicUsize>,
    delayed: Arc<AtomicUsize>,
    owner: JoinHandle<AnyhowResult<()>>,
}

#[derive(Clone, Copy)]
enum ControlWireEvent {
    CancelRequest(u32),
    CancelDiagnostic,
    SelectRequest(u32),
    SelectWithValueRequest,
    RcbReadRequest,
    ConfirmedResponse(u32),
    QueryRequest(u32),
    Other,
}

#[derive(Clone, Copy)]
enum ProxyFault {
    DelaySelect(Duration),
    DelayCancel(Duration),
    DelayQuery(Duration),
    ReverseCancelDiagnostic,
}

fn control_wire_event_in_tpkt(
    packet: &[u8],
    reassembly: &mut Reassembler,
) -> AnyhowResult<Option<ControlWireEvent>> {
    let tpdu = Tpdu::decode(Bytes::copy_from_slice(
        packet.get(4..).ok_or_else(|| anyhow!("short TPKT"))?,
    ))?;
    let Tpdu::Data {
        end_of_tsdu,
        payload,
    } = tpdu
    else {
        return Ok(None);
    };
    let Some(tsdu) = reassembly.push(end_of_tsdu, payload)? else {
        return Ok(None);
    };
    let Spdu::Data(data) = session_wire::decode_tsdu(
        &tsdu,
        &mut SessionWireDecodeBudget::new(SessionWireLimits::default())?,
    )?
    else {
        return Ok(None);
    };
    let mut decode = association::budget()?;
    let Ppdu::Data(UserData::Fully(mut values)) = presentation_wire::decode(
        data,
        Service::Data { simple: false },
        PresentationWireLimits::default(),
        &mut decode,
    )?
    else {
        return Err(anyhow!("unexpected Presentation data in control proxy"));
    };
    if values.len() != 1 || values[0].context_id != 3 {
        return Err(anyhow!("control proxy received another MMS context"));
    }
    let EmbeddedValue::SingleAsn1(value) = values.remove(0).value else {
        return Err(anyhow!("control proxy received no ASN.1 value"));
    };
    let end = value
        .offset
        .checked_add(value.encoded_len)
        .ok_or_else(|| anyhow!("control proxy source bounds overflow"))?;
    let raw = data
        .get(value.offset..end)
        .ok_or_else(|| anyhow!("control proxy source bounds invalid"))?;
    let event = match mms::decode(raw, MmsLimits::default(), &mut decode)? {
        Pdu::Request {
            invoke_id,
            service:
                Request::Write {
                    access: VariableAccess::Explicit(names),
                    ..
                },
        } if names.iter().any(|name| {
            matches!(&name.name, ObjectName::Domain { item, .. } if item.ends_with("$Cancel"))
        }) => ControlWireEvent::CancelRequest(invoke_id),
        Pdu::Request {
            service:
                Request::Write {
                    access: VariableAccess::Explicit(names),
                    ..
                },
            ..
        } if names.iter().any(|name| {
            matches!(&name.name, ObjectName::Domain { item, .. } if item.ends_with("$SBOw"))
        }) => ControlWireEvent::SelectWithValueRequest,
        Pdu::Request {
            invoke_id,
            service:
                Request::Read {
                    access: VariableAccess::Explicit(names),
                    ..
                },
        } if names.iter().any(|name| {
            matches!(&name.name, ObjectName::Domain { item, .. } if item.ends_with("$SBO"))
        }) => ControlWireEvent::SelectRequest(invoke_id),
        Pdu::Request {
            service:
                Request::Read {
                    access: VariableAccess::Explicit(names),
                    ..
                },
            ..
        } if names.iter().any(|name| {
            matches!(&name.name, ObjectName::Domain { item, .. } if item == "LLN0$RP$ControlEventsRCB01")
        }) => ControlWireEvent::RcbReadRequest,
        Pdu::Request { invoke_id, service: Request::GetNameList { .. }
            | Request::GetVariableAccessAttributes(_)
            | Request::GetNamedVariableListAttributes(_) } => ControlWireEvent::QueryRequest(invoke_id),
        Pdu::Response { invoke_id, .. } | Pdu::ConfirmedError { invoke_id, .. } => {
            ControlWireEvent::ConfirmedResponse(invoke_id)
        }
        Pdu::Reject(Reject {
            invoke_id: Some(invoke_id),
            ..
        }) => ControlWireEvent::ConfirmedResponse(invoke_id),
        Pdu::Unconfirmed(report) => match control::classify(report)? {
            Some(ControlReport::ApplicationError(error))
                if error.object_reference.ends_with("$Cancel") =>
            {
                ControlWireEvent::CancelDiagnostic
            }
            _ => ControlWireEvent::Other,
        },
        _ => ControlWireEvent::Other,
    };
    Ok(Some(event))
}

impl DelayedResponseProxy {
    async fn start(upstream: SocketAddr, fault: ProxyFault) -> AnyhowResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let armed = Arc::new(AtomicBool::new(false));
        let delayed_invokes = Arc::new(Mutex::new(Vec::<u32>::new()));
        let seen = Arc::new(Notify::new());
        let seen_count = Arc::new(AtomicUsize::new(0));
        let select_with_value_after_request = Arc::new(AtomicUsize::new(0));
        let health_reads_after_request = Arc::new(AtomicUsize::new(0));
        let delayed = Arc::new(AtomicUsize::new(0));
        let proxy_armed = Arc::clone(&armed);
        let upstream_delayed = Arc::clone(&delayed_invokes);
        let downstream_delayed = Arc::clone(&delayed_invokes);
        let proxy_seen = Arc::clone(&seen);
        let proxy_seen_count = Arc::clone(&seen_count);
        let proxy_select_with_value = Arc::clone(&select_with_value_after_request);
        let proxy_health_reads = Arc::clone(&health_reads_after_request);
        let proxy_delayed = Arc::clone(&delayed);
        let owner = tokio::spawn(async move {
            let (client, _) = listener.accept().await?;
            let server = TcpStream::connect(upstream).await?;
            let (mut cr, mut cw) = client.into_split();
            let (mut sr, mut sw) = server.into_split();
            let upstream = async {
                let mut reassembly = Reassembler::new(TransportLimits::default())?;
                loop {
                    let frame = match read_tpkt(&mut cr).await {
                        Ok(frame) => frame,
                        Err(cause) => return Err::<(), AnyhowError>(cause),
                    };
                    let event = control_wire_event_in_tpkt(&frame, &mut reassembly)?;
                    if proxy_armed.load(Ordering::Acquire) {
                        let delayed_invoke = match (fault, event) {
                            (
                                ProxyFault::DelaySelect(_),
                                Some(ControlWireEvent::SelectRequest(invoke_id)),
                            )
                            | (
                                ProxyFault::DelayCancel(_) | ProxyFault::ReverseCancelDiagnostic,
                                Some(ControlWireEvent::CancelRequest(invoke_id)),
                            ) => Some(invoke_id),
                            (
                                ProxyFault::DelayQuery(_),
                                Some(ControlWireEvent::QueryRequest(invoke_id)),
                            ) => Some(invoke_id),
                            _ => None,
                        };
                        if let Some(invoke_id) = delayed_invoke {
                            let mut invokes = upstream_delayed
                                .lock()
                                .map_err(|_| anyhow!("delayed invoke registry poisoned"))?;
                            if invokes.len() >= 16 || invokes.contains(&invoke_id) {
                                return Err(anyhow!(
                                    "delayed invoke registry exhausted or repeated"
                                ));
                            }
                            invokes.push(invoke_id);
                            proxy_seen_count.fetch_add(1, Ordering::AcqRel);
                            proxy_seen.notify_one();
                        }
                    }
                    if matches!(event, Some(ControlWireEvent::RcbReadRequest))
                        && proxy_seen_count.load(Ordering::Acquire) > 0
                    {
                        proxy_health_reads.fetch_add(1, Ordering::AcqRel);
                    }
                    if matches!(event, Some(ControlWireEvent::SelectWithValueRequest))
                        && proxy_seen_count.load(Ordering::Acquire) > 0
                    {
                        proxy_select_with_value.fetch_add(1, Ordering::AcqRel);
                    }
                    sw.write_all(&frame).await?;
                }
            };
            let (frames, mut received_frames) = mpsc::channel::<Vec<u8>>(16);
            let downstream_reader = async {
                loop {
                    let frame = read_tpkt(&mut sr).await?;
                    if frames.send(frame).await.is_err() {
                        break;
                    }
                }
                Ok::<(), AnyhowError>(())
            };
            let downstream_writer = async {
                let mut reassembly = Reassembler::new(TransportLimits::default())?;
                let mut delayed_frames = VecDeque::<(Instant, Vec<u8>)>::new();
                let mut pending_diagnostic = None::<Vec<u8>>;
                let mut reader_open = true;
                loop {
                    if !reader_open && delayed_frames.is_empty() {
                        if pending_diagnostic.is_some() {
                            return Err(anyhow!("Cancel diagnostic lost its negative response"));
                        }
                        return Ok::<(), AnyhowError>(());
                    }
                    let due = delayed_frames.front().map(|(due, _)| *due);
                    tokio::select! {
                        biased;
                        _ = async {
                            match due {
                                Some(due) => time::sleep_until(due.into()).await,
                                None => future::pending().await,
                            }
                        } => {
                            let (_, frame) = delayed_frames.pop_front()
                                .ok_or_else(|| anyhow!("delayed Cancel timer lost its response"))?;
                            cw.write_all(&frame).await?;
                        }
                        frame = received_frames.recv(), if reader_open => {
                            let Some(frame) = frame else {
                                reader_open = false;
                                continue;
                            };
                            let event = control_wire_event_in_tpkt(&frame, &mut reassembly)?;
                            if matches!(fault, ProxyFault::ReverseCancelDiagnostic)
                                && matches!(event, Some(ControlWireEvent::CancelDiagnostic))
                                && proxy_seen_count.load(Ordering::Acquire) > 0
                            {
                                if pending_diagnostic.replace(frame).is_some() {
                                    return Err(anyhow!("reordered Cancel diagnosis repeated"));
                                }
                                proxy_delayed.fetch_add(1, Ordering::AcqRel);
                                continue;
                            }
                            if let Some(ControlWireEvent::ConfirmedResponse(invoke_id)) = event {
                                let delayed = {
                                    let mut invokes = downstream_delayed
                                        .lock()
                                        .map_err(|_| anyhow!("delayed invoke registry poisoned"))?;
                                    invokes.iter().position(|candidate| *candidate == invoke_id)
                                        .map(|index| invokes.swap_remove(index))
                                        .is_some()
                                };
                                if delayed {
                                    if matches!(fault, ProxyFault::ReverseCancelDiagnostic) {
                                        let diagnostic = pending_diagnostic.take()
                                            .ok_or_else(|| anyhow!("negative Cancel response lacked its preceding diagnosis"))?;
                                        cw.write_all(&frame).await?;
                                        cw.write_all(&diagnostic).await?;
                                        continue;
                                    }
                                    if delayed_frames.len() >= 16 {
                                        return Err(anyhow!("delayed response queue exhausted"));
                                    }
                                    let delay = match fault {
                                        ProxyFault::DelaySelect(delay) | ProxyFault::DelayCancel(delay) | ProxyFault::DelayQuery(delay) => delay,
                                        ProxyFault::ReverseCancelDiagnostic => return Err(anyhow!("reorder mode queued a delayed response")),
                                    };
                                    proxy_delayed.fetch_add(1, Ordering::AcqRel);
                                    let due = Instant::now()
                                        .checked_add(delay)
                                        .ok_or_else(|| anyhow!("delayed response deadline overflow"))?;
                                    delayed_frames.push_back((due, frame));
                                    continue;
                                }
                            }
                            cw.write_all(&frame).await?;
                        }
                    }
                }
            };
            let downstream = async {
                tokio::try_join!(downstream_reader, downstream_writer)?;
                Ok::<(), AnyhowError>(())
            };
            tokio::select! { result = upstream => result, result = downstream => result }
        });
        Ok(Self {
            port,
            armed,
            seen,
            seen_count,
            select_with_value_after_request,
            health_reads_after_request,
            delayed,
            owner,
        })
    }

    async fn stop(self) {
        self.owner.abort();
        let _ = self.owner.await;
    }
}

async fn verify_distinct_late_cancels(
    handle: &Arc<MmsHandle>,
    device: Arc<dyn RuntimeDevice>,
    normal: Arc<dyn RuntimePoint>,
    enhanced: Arc<dyn RuntimePoint>,
    proxy: &DelayedResponseProxy,
) -> AnyhowResult<()> {
    assert_eq!(
        handle.live.load().as_ref().map(|live| live.calling_window),
        Some(4)
    );
    proxy.armed.store(true, Ordering::Release);
    let mut calls = JoinSet::new();
    let result = async {
        let normal_progress = Arc::new(CoProgress::default());
        let enhanced_progress = Arc::new(CoProgress::default());
        for (point, progress) in [
            (normal, Arc::clone(&normal_progress)),
            (enhanced, Arc::clone(&enhanced_progress)),
        ] {
            let value = NGValue::Boolean(true);
            let authority = co_context(
                handle,
                &device,
                &point,
                &value,
                progress,
                Duration::from_millis(1_500),
            )?;
            let owner = Arc::clone(handle);
            let target = Arc::clone(&device);
            calls.spawn(async move { owner.write_point(target, point, &value, authority).await });
        }
        timeout(Duration::from_secs(2), async {
            while proxy.seen_count.load(Ordering::Acquire) < 2 {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let mut finished = 0;
        while let Some(joined) = calls.join_next().await {
            let outcome = joined?;
            assert!(matches!(
                outcome,
                Err(DriverError::Timeout(_)) | Ok(ControlOutcome::SentWithoutConfirmation { .. })
            ));
            finished += 1;
        }
        assert_eq!(finished, 2);
        timeout(Duration::from_secs(5), async {
            while normal_progress.released.load(Ordering::Acquire) == 0
                || enhanced_progress.released.load(Ordering::Acquire) == 0
            {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_eq!(proxy.delayed.load(Ordering::Acquire), 2);
        assert_eq!(proxy.seen_count.load(Ordering::Acquire), 2);
        assert_eq!(normal_progress.released.load(Ordering::Acquire), 1);
        assert_eq!(enhanced_progress.released.load(Ordering::Acquire), 1);
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    calls.shutdown().await;
    result
}

#[tokio::test]
#[ignore = "requires the fixed-commit external libIEC61850 operate-many control peer"]
async fn reference_peer_late_cancel_response_releases_the_original_selection() -> AnyhowResult<()> {
    let upstream: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !upstream.ip().is_loopback() {
        return Err(anyhow!("late Cancel peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(
        upstream,
        ProxyFault::DelayCancel(Duration::from_millis(2_500)),
    )
    .await?;
    let OperateManyFixture {
        context,
        device,
        point,
    } = operate_many_context(proxy.port, 2_500)?;
    let (_, task, handle) = ready(context).await?;
    proxy.armed.store(true, Ordering::Release);
    let result = async {
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        progress.release_delay_ms.store(1_800, Ordering::Release);
        let authority = co_context(
            &handle,
            &device,
            &point,
            &value,
            Arc::clone(&progress),
            Duration::from_millis(1_500),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(&point), &value, authority)
            .await;
        if !matches!(
            outcome,
            Err(DriverError::Timeout(_))
                | Ok(ControlOutcome::SentWithoutConfirmation { .. })
        ) {
            return Err(anyhow!(
                "late Cancel did not retain its submitted request: {outcome:?}; phases={:?}; selected={}; retained={}; released={}",
                progress.phases.lock().map_err(|_| anyhow!("phases poisoned"))?,
                progress.selected.load(Ordering::Acquire),
                progress.retained.lock().map_err(|_| anyhow!("retained poisoned"))?.len(),
                progress.released.load(Ordering::Acquire),
            ));
        }
        timeout(Duration::from_secs(2), proxy.seen.notified()).await?;
        timeout(Duration::from_secs(5), async {
            while progress.released.load(Ordering::Acquire) == 0 {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_eq!(progress.released.load(Ordering::Acquire), 1);
        assert_eq!(
            *progress
                .phases
                .lock()
                .map_err(|_| anyhow!("phases poisoned"))?,
            [
                ControlSendPhase::Select,
                ControlSendPhase::Operate,
                ControlSendPhase::Cancel,
            ]
        );
        assert!(handle.live.load().is_some());
        let retry_progress = Arc::new(CoProgress::default());
        let retry = co_context(
            &handle,
            &device,
            &point,
            &value,
            Arc::clone(&retry_progress),
            Duration::from_secs(6),
        )?;
        assert!(matches!(
            handle
                .write_point(Arc::clone(&device), Arc::clone(&point), &value, retry)
                .await?,
            ControlOutcome::ServiceAccepted { .. }
        ));
        let selected_only = Arc::new(CoProgress::default());
        selected_only
            .deny_operate_once
            .store(true, Ordering::Release);
        let authority = co_context(
            &handle,
            &device,
            &point,
            &value,
            Arc::clone(&selected_only),
            Duration::from_millis(1_500),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(&point), &value, authority)
            .await;
        assert!(matches!(
            outcome,
            Err(DriverError::Timeout(_))
                | Ok(ControlOutcome::SentWithoutConfirmation { .. })
        ));
        timeout(Duration::from_secs(5), async {
            while selected_only.cancelled.load(Ordering::Acquire) == 0 {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_eq!(selected_only.cancelled.load(Ordering::Acquire), 1);
        assert_eq!(
            *selected_only
                .phases
                .lock()
                .map_err(|_| anyhow!("phases poisoned"))?,
            [ControlSendPhase::Select, ControlSendPhase::Cancel]
        );
        let final_progress = Arc::new(CoProgress::default());
        let final_authority = co_context(
            &handle,
            &device,
            &point,
            &value,
            Arc::clone(&final_progress),
            Duration::from_secs(6),
        )?;
        assert!(matches!(
            handle
                .write_point(Arc::clone(&device), Arc::clone(&point), &value, final_authority)
                .await?,
            ControlOutcome::ServiceAccepted { .. }
        ));
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    proxy.stop().await;
    result
}

#[tokio::test]
#[ignore = "requires the fixed-commit external libIEC61850 operate-many control peer"]
async fn reference_peer_cancel_response_beyond_evidence_grace_never_claims_release(
) -> AnyhowResult<()> {
    let upstream: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !upstream.ip().is_loopback() {
        return Err(anyhow!("expired Cancel peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(
        upstream,
        ProxyFault::DelayCancel(Duration::from_millis(2_500)),
    )
    .await?;
    let OperateManyFixture {
        context,
        device,
        point,
    } = operate_many_context(proxy.port, 500)?;
    let (_, task, handle) = ready(context).await?;
    proxy.armed.store(true, Ordering::Release);
    let result = async {
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        let authority = co_context(
            &handle,
            &device,
            &point,
            &value,
            Arc::clone(&progress),
            Duration::from_millis(1_500),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(&point), &value, authority)
            .await;
        assert!(matches!(
            outcome,
            Err(DriverError::Timeout(_)) | Ok(ControlOutcome::SentWithoutConfirmation { .. })
        ));
        timeout(Duration::from_secs(2), proxy.seen.notified()).await?;
        time::sleep(Duration::from_secs(3)).await;
        assert_eq!(progress.released.load(Ordering::Acquire), 0);
        assert_eq!(progress.cancelled.load(Ordering::Acquire), 0);
        assert_eq!(
            *progress
                .phases
                .lock()
                .map_err(|_| anyhow!("phases poisoned"))?,
            [
                ControlSendPhase::Select,
                ControlSendPhase::Operate,
                ControlSendPhase::Cancel,
            ]
        );
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    proxy.stop().await;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 operate-many peer rejecting Cancel during Operate"]
async fn reference_peer_negative_cancel_keeps_the_original_operate_unresolved() -> AnyhowResult<()>
{
    let address: SocketAddr = env::var("NG_IEC61850_CANCEL_REJECT_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("negative Cancel peer must be loopback"));
    }
    let OperateManyFixture {
        context,
        device,
        point,
    } = operate_many_context(address.port(), 5_000)?;
    let (_, task, handle) = ready(context).await?;
    let result = async {
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        let authority = co_context(
            &handle,
            &device,
            &point,
            &value,
            Arc::clone(&progress),
            Duration::from_secs(6),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(&point), &value, authority)
            .await?;
        assert!(
            matches!(&outcome, ControlOutcome::Indeterminate { .. }),
            "negative Cancel returned {outcome:?}; phases={:?}; released={}",
            progress.phases.lock().map(|phases| phases.clone()),
            progress.released.load(Ordering::Acquire),
        );
        assert_eq!(progress.selected.load(Ordering::Acquire), 1);
        assert_eq!(
            progress
                .retained
                .lock()
                .map_err(|_| anyhow!("retained result poisoned"))?
                .len(),
            1
        );
        assert_eq!(progress.released.load(Ordering::Acquire), 0);
        assert_eq!(
            *progress
                .phases
                .lock()
                .map_err(|_| anyhow!("phases poisoned"))?,
            [
                ControlSendPhase::Select,
                ControlSendPhase::Operate,
                ControlSendPhase::Cancel,
            ]
        );
        time::sleep(Duration::from_secs(3)).await;
        assert_eq!(progress.released.load(Ordering::Acquire), 0);
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit negative-Cancel peer and a protocol-order fault proxy"]
async fn reference_peer_reversed_cancel_diagnostic_closes_without_releasing_selection(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_CANCEL_REORDER_POLL_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("reordered Cancel peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(address, ProxyFault::ReverseCancelDiagnostic).await?;
    let OperateManyFixture {
        context,
        device,
        point,
    } = operate_many_context(proxy.port, 5_000)?;
    let (_, task, handle) = ready(context).await?;
    proxy.armed.store(true, Ordering::Release);
    let result = async {
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        let authority = co_context(
            &handle,
            &device,
            &point,
            &value,
            Arc::clone(&progress),
            Duration::from_secs(6),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(&point), &value, authority)
            .await?;
        assert!(
            matches!(outcome, ControlOutcome::Indeterminate { .. }),
            "reversed Cancel diagnosis returned {outcome:?}"
        );
        timeout(Duration::from_secs(2), proxy.seen.notified()).await?;
        assert_eq!(proxy.delayed.load(Ordering::Acquire), 1);
        timeout(Duration::from_secs(2), async {
            while handle.live.load().is_some() {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("out-of-order Cancel diagnosis did not close its association")?;
        assert_eq!(progress.released.load(Ordering::Acquire), 0);
        assert_eq!(
            progress
                .retained
                .lock()
                .map_err(|_| anyhow!("retained result poisoned"))?
                .len(),
            1
        );
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    proxy.stop().await;
    result
}

fn window_matrix_size() -> AnyhowResult<u16> {
    let window = env::var("NG_IEC61850_WINDOW_MATRIX_SIZE")?.parse()?;
    if !matches!(window, 1 | 2) {
        return Err(anyhow!(
            "window matrix requires a negotiated size of 1 or 2"
        ));
    }
    Ok(window)
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 operate-many peer"]
async fn reference_peer_operate_many_negotiates_four_calling_slots() -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("control window peer must be loopback"));
    }
    let OperateManyFixture { context, .. } = operate_many_context(address.port(), 5_000)?;
    let (_, task, handle) = ready(context).await?;
    let window = handle
        .live
        .load()
        .as_ref()
        .map(|live| live.calling_window)
        .context("operate-many peer has no active association")?;
    task.stop().await?;
    assert_eq!(window, 4);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a fixed-commit libIEC61850 peer built with a 1- or 2-call MMS window"]
async fn reference_peer_window_matrix_poll_never_sends_past_the_negotiated_window(
) -> AnyhowResult<()> {
    let expected = window_matrix_size()?;
    let address: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("window matrix control peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(
        address,
        ProxyFault::DelayCancel(Duration::from_millis(2_500)),
    )
    .await?;
    let OperateManyPairFixture {
        context,
        device,
        normal,
        enhanced,
    } = operate_many_pair_context(proxy.port, 5_000)?;
    let (_, task, handle) = ready(context).await?;
    assert_eq!(
        handle.live.load().as_ref().map(|live| live.calling_window),
        Some(expected)
    );
    proxy.armed.store(true, Ordering::Release);
    let mut calls = JoinSet::new();
    let result = async {
        let first_value = NGValue::Boolean(true);
        let first_progress = Arc::new(CoProgress::default());
        let first_authority = co_context(
            &handle,
            &device,
            &normal,
            &first_value,
            Arc::clone(&first_progress),
            Duration::from_millis(1_500),
        )?;
        let owner = Arc::clone(&handle);
        let target = Arc::clone(&device);
        calls.spawn(async move {
            (
                "normal",
                owner
                    .write_point(target, normal, &first_value, first_authority)
                    .await,
            )
        });
        timeout(Duration::from_secs(2), proxy.seen.notified()).await?;
        proxy.armed.store(false, Ordering::Release);
        let second_value = NGValue::Boolean(true);
        let second_progress = Arc::new(CoProgress::default());
        let second_authority = co_context(
            &handle,
            &device,
            &enhanced,
            &second_value,
            Arc::clone(&second_progress),
            Duration::from_secs(6),
        )?;
        let owner = Arc::clone(&handle);
        calls.spawn(async move {
            (
                "enhanced",
                owner
                    .write_point(device, enhanced, &second_value, second_authority)
                    .await,
            )
        });
        if expected == 1 {
            time::sleep(Duration::from_millis(1_800)).await;
            assert_eq!(
                proxy
                    .select_with_value_after_request
                    .load(Ordering::Acquire),
                0,
                "SBOw wire request crossed the sole negotiated calling slot"
            );
        } else {
            timeout(Duration::from_millis(1_800), async {
                while proxy
                    .select_with_value_after_request
                    .load(Ordering::Acquire)
                    == 0
                {
                    time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .context("SBOw did not use the second calling slot before Cancel evidence")?;
            assert_eq!(
                proxy
                    .select_with_value_after_request
                    .load(Ordering::Acquire),
                1
            );
        }
        assert_eq!(first_progress.released.load(Ordering::Acquire), 0);
        let mut normal_result = None;
        let mut enhanced_result = None;
        while let Some(joined) = timeout(Duration::from_secs(8), calls.join_next()).await? {
            let (kind, outcome) = joined?;
            match kind {
                "normal" => normal_result = Some(outcome),
                "enhanced" => enhanced_result = Some(outcome),
                _ => return Err(anyhow!("unknown window matrix control")),
            }
        }
        assert!(matches!(
            normal_result.context("normal window control missing")?,
            Err(DriverError::Timeout(_)) | Ok(ControlOutcome::SentWithoutConfirmation { .. })
        ));
        assert!(matches!(
            enhanced_result.context("enhanced window control missing")?,
            Ok(ControlOutcome::ProtocolSucceeded { .. })
        ));
        timeout(Duration::from_secs(5), async {
            while first_progress.released.load(Ordering::Acquire) == 0 {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_eq!(second_progress.released.load(Ordering::Acquire), 1);
        assert_eq!(
            proxy
                .select_with_value_after_request
                .load(Ordering::Acquire),
            1
        );
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    proxy.stop().await;
    calls.shutdown().await;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external operate-many peer and concurrent control owner"]
async fn reference_peer_distinct_controls_progress_while_another_cancel_response_is_late(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("concurrent control peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(
        address,
        ProxyFault::DelayCancel(Duration::from_millis(2_500)),
    )
    .await?;
    let OperateManyPairFixture {
        context,
        device,
        normal: point,
        enhanced,
    } = operate_many_pair_context(proxy.port, 5_000)?;
    let (_, task, handle) = ready(context).await?;
    let window = handle
        .live
        .load()
        .as_ref()
        .map(|live| live.calling_window)
        .context("concurrent peer has no active association")?;
    assert_eq!(window, 4);
    proxy.armed.store(true, Ordering::Release);
    let mut calls = JoinSet::new();
    let result = async {
        let first_value = NGValue::Boolean(true);
        let first_progress = Arc::new(CoProgress::default());
        let first_authority = co_context(
            &handle,
            &device,
            &point,
            &first_value,
            Arc::clone(&first_progress),
            Duration::from_millis(1_500),
        )?;
        let first_handle = Arc::clone(&handle);
        let first_device = Arc::clone(&device);
        let first_point = Arc::clone(&point);
        calls.spawn(async move {
            (
                "normal",
                first_handle
                    .write_point(first_device, first_point, &first_value, first_authority)
                    .await,
            )
        });
        timeout(Duration::from_secs(2), proxy.seen.notified()).await?;
        proxy.armed.store(false, Ordering::Release);
        let second_value = NGValue::Boolean(true);
        let second_progress = Arc::new(CoProgress::default());
        let second_authority = co_context(
            &handle,
            &device,
            &enhanced,
            &second_value,
            Arc::clone(&second_progress),
            Duration::from_secs(6),
        )?;
        let second_handle = Arc::clone(&handle);
        let second_device = Arc::clone(&device);
        calls.spawn(async move {
            (
                "enhanced",
                second_handle
                    .write_point(second_device, enhanced, &second_value, second_authority)
                    .await,
            )
        });
        timeout(Duration::from_secs(1), async {
            loop {
                if !second_progress
                    .phases
                    .lock()
                    .map_err(|_| anyhow!("second phase audit poisoned"))?
                    .is_empty()
                {
                    return Ok::<(), AnyhowError>(());
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            anyhow!(
                "a distinct control received no grant with {window} negotiated slots while Cancel evidence was outstanding"
            )
        })??;
        let duplicate_value = NGValue::Boolean(true);
        let duplicate_progress = Arc::new(CoProgress::default());
        let duplicate_authority = co_context(
            &handle,
            &device,
            &point,
            &duplicate_value,
            Arc::clone(&duplicate_progress),
            Duration::from_secs(2),
        )?;
        let duplicate = handle
            .write_point(
                Arc::clone(&device),
                Arc::clone(&point),
                &duplicate_value,
                duplicate_authority,
            )
            .await;
        assert!(
            matches!(&duplicate, Err(DriverError::InvalidStateError(_))),
            "same-object control was admitted: {duplicate:?}"
        );
        assert!(duplicate_progress
            .phases
            .lock()
            .map_err(|_| anyhow!("duplicate phase audit poisoned"))?
            .is_empty());
        let mut normal = None;
        let mut enhanced = None;
        while let Some(joined) = calls.join_next().await {
            let (kind, outcome) = joined?;
            match kind {
                "normal" => normal = Some(outcome),
                "enhanced" => enhanced = Some(outcome),
                _ => return Err(anyhow!("unknown concurrent control kind")),
            }
        }
        assert!(matches!(
            normal.context("normal control did not complete")?,
            Err(DriverError::Timeout(_))
                | Ok(ControlOutcome::SentWithoutConfirmation { .. })
        ));
        let enhanced_outcome = enhanced.context("enhanced control did not complete")?;
        assert!(
            matches!(&enhanced_outcome, Ok(ControlOutcome::ProtocolSucceeded { .. })),
            "concurrent enhanced control returned {enhanced_outcome:?}; phases={:?}; first_release={}; second_release={}; live={}",
            second_progress.phases.lock().map(|phases| phases.clone()),
            first_progress.released.load(Ordering::Acquire),
            second_progress.released.load(Ordering::Acquire),
            handle.live.load().is_some(),
        );
        assert_eq!(second_progress.released.load(Ordering::Acquire), 1);
        assert_eq!(first_progress.released.load(Ordering::Acquire), 0);
        timeout(Duration::from_secs(5), async {
            while first_progress.released.load(Ordering::Acquire) == 0 {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_eq!(first_progress.released.load(Ordering::Acquire), 1);
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    proxy.stop().await;
    calls.shutdown().await;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external operate-many peer with two delayed Cancel responses"]
async fn reference_peer_distinct_late_cancels_retain_their_own_invoke_ids() -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("multi-Cancel peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(
        address,
        ProxyFault::DelayCancel(Duration::from_millis(2_500)),
    )
    .await?;
    let OperateManyPairFixture {
        context,
        device,
        normal,
        enhanced,
    } = operate_many_pair_context(proxy.port, 5_000)?;
    let (_, task, handle) = ready(context).await?;
    let result = verify_distinct_late_cancels(&handle, device, normal, enhanced, &proxy).await;
    task.stop().await?;
    proxy.stop().await;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 operate-many control peer with URCB"]
async fn reference_peer_report_mode_operate_many_releases_and_health_recovers() -> AnyhowResult<()>
{
    let address: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("operate-many report peer must be loopback"));
    }
    let fixture = operate_many_report_context(address.port(), control_health_limits())?;
    let device = Arc::clone(fixture.context.devices.first().context("report device")?);
    let (_, task, handle) = ready(fixture.context).await?;
    let result = async {
        for (index, enhanced) in [(1, false), (3, true)] {
            let point = &fixture.points[index];
            for requested in [true, false, true] {
                let value = NGValue::Boolean(requested);
                let progress = Arc::new(CoProgress::default());
                let authority = co_context(
                    &handle,
                    &device,
                    point,
                    &value,
                    Arc::clone(&progress),
                    Duration::from_secs(6),
                )?;
                let outcome = handle
                    .write_point(Arc::clone(&device), Arc::clone(point), &value, authority)
                    .await?;
                assert!(matches!(
                    (enhanced, requested, &outcome),
                    (false, _, ControlOutcome::ServiceAccepted { .. })
                        | (true, true, ControlOutcome::ProtocolSucceeded { .. })
                        | (true, false, ControlOutcome::ProtocolRejected { .. })
                ));
                assert_eq!(progress.released.load(Ordering::Acquire), 1);
                assert_eq!(
                    *progress
                        .phases
                        .lock()
                        .map_err(|_| anyhow!("phases poisoned"))?,
                    [
                        if enhanced {
                            ControlSendPhase::SelectWithValue
                        } else {
                            ControlSendPhase::Select
                        },
                        ControlSendPhase::Operate,
                        ControlSendPhase::Cancel,
                    ]
                );
                assert!(handle.live.load().is_some());
            }
        }
        time::sleep(Duration::from_millis(1_200)).await;
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 operate-many peer with URCB"]
async fn reference_peer_report_mode_keeps_cancel_correlation_after_the_caller_expires(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("late report Cancel peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(
        address,
        ProxyFault::DelayCancel(Duration::from_millis(2_500)),
    )
    .await?;
    let fixture = operate_many_report_context(proxy.port, control_health_limits())?;
    let point = Arc::clone(&fixture.points[1]);
    let device = Arc::clone(fixture.context.devices.first().context("report device")?);
    let (supervisor, task, handle) = ready(fixture.context).await?;
    proxy.armed.store(true, Ordering::Release);
    let result = async {
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        let authority = co_context(
            &handle,
            &device,
            &point,
            &value,
            Arc::clone(&progress),
            Duration::from_millis(1_500),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(&point), &value, authority)
            .await;
        assert!(matches!(
            &outcome,
            Err(DriverError::Timeout(_)) | Ok(ControlOutcome::SentWithoutConfirmation { .. })
        ));
        timeout(Duration::from_secs(2), proxy.seen.notified()).await?;
        timeout(Duration::from_secs(5), async {
            while progress.released.load(Ordering::Acquire) == 0 {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            anyhow!(
                "late report Cancel did not persist release: outcome={outcome:?}, phases={:?}, retained={:?}, delayed={}, live={}, supervisor={:?}",
                progress.phases.lock().map(|phases| phases.clone()),
                progress.retained.lock().map(|outcomes| outcomes.len()),
                proxy.delayed.load(Ordering::Acquire),
                handle.live.load().is_some(),
                supervisor.subscribe_state().borrow().phase,
            )
        })?;
        assert_eq!(progress.released.load(Ordering::Acquire), 1);
        assert_eq!(proxy.delayed.load(Ordering::Acquire), 1);
        assert_eq!(
            *progress
                .phases
                .lock()
                .map_err(|_| anyhow!("phases poisoned"))?,
            [
                ControlSendPhase::Select,
                ControlSendPhase::Operate,
                ControlSendPhase::Cancel,
            ]
        );
        assert!(handle.live.load().is_some());
        time::sleep(Duration::from_millis(1_200)).await;
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    proxy.stop().await;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external operate-many peer with URCB and delayed Cancel response"]
async fn reference_peer_report_mode_advances_distinct_control_during_late_cancel(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("concurrent report control peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(
        address,
        ProxyFault::DelayCancel(Duration::from_millis(2_500)),
    )
    .await?;
    let fixture = operate_many_report_context(proxy.port, control_health_limits())?;
    let device = Arc::clone(fixture.context.devices.first().context("report device")?);
    let normal = Arc::clone(&fixture.points[1]);
    let enhanced = Arc::clone(&fixture.points[3]);
    let (_, task, handle) = ready(fixture.context).await?;
    let window = handle
        .live
        .load()
        .as_ref()
        .map(|live| live.calling_window)
        .context("report peer has no active association")?;
    assert_eq!(window, 4);
    proxy.armed.store(true, Ordering::Release);
    let mut calls = JoinSet::new();
    let result = async {
        let first_value = NGValue::Boolean(true);
        let first_progress = Arc::new(CoProgress::default());
        let first_authority = co_context(
            &handle,
            &device,
            &normal,
            &first_value,
            Arc::clone(&first_progress),
            Duration::from_millis(1_500),
        )?;
        let first_handle = Arc::clone(&handle);
        let first_device = Arc::clone(&device);
        calls.spawn(async move {
            first_handle
                .write_point(first_device, normal, &first_value, first_authority)
                .await
        });
        timeout(Duration::from_secs(2), proxy.seen.notified()).await?;
        proxy.armed.store(false, Ordering::Release);
        let second_value = NGValue::Boolean(true);
        let second_progress = Arc::new(CoProgress::default());
        let second_authority = co_context(
            &handle,
            &device,
            &enhanced,
            &second_value,
            Arc::clone(&second_progress),
            Duration::from_secs(6),
        )?;
        let second = handle.write_point(
            Arc::clone(&device),
            enhanced,
            &second_value,
            second_authority,
        );
        let second = timeout(Duration::from_secs(2), second).await?;
        assert!(
            matches!(second, Ok(ControlOutcome::ProtocolSucceeded { .. })),
            "distinct enhanced report control returned {second:?}"
        );
        assert!(
            !second_progress
                .phases
                .lock()
                .map_err(|_| anyhow!("enhanced phase audit poisoned"))?
                .is_empty(),
            "report mode granted no distinct control in {window} calling slots"
        );
        timeout(Duration::from_millis(1_500), async {
            while proxy.health_reads_after_request.load(Ordering::Acquire) == 0 {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("RCB health Read did not use a free calling slot during late Cancel")?;
        assert_eq!(first_progress.released.load(Ordering::Acquire), 0);
        let first = calls
            .join_next()
            .await
            .context("first report control missing")??;
        assert!(matches!(
            first,
            Err(DriverError::Timeout(_)) | Ok(ControlOutcome::SentWithoutConfirmation { .. })
        ));
        assert_eq!(second_progress.released.load(Ordering::Acquire), 1);
        timeout(Duration::from_secs(5), async {
            while first_progress.released.load(Ordering::Acquire) == 0 {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    proxy.stop().await;
    calls.shutdown().await;
    result
}

#[tokio::test]
#[ignore = "requires a fixed-commit libIEC61850 URCB peer built with a 1- or 2-call MMS window"]
async fn reference_peer_window_matrix_rcb_health_respects_the_last_control_slot() -> AnyhowResult<()>
{
    let expected = window_matrix_size()?;
    let address: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("window matrix report peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(
        address,
        ProxyFault::DelayCancel(Duration::from_millis(2_500)),
    )
    .await?;
    let fixture = operate_many_report_context(proxy.port, control_health_limits())?;
    let device = Arc::clone(fixture.context.devices.first().context("report device")?);
    let normal = Arc::clone(&fixture.points[1]);
    let (_, task, handle) = ready(fixture.context).await?;
    assert_eq!(
        handle.live.load().as_ref().map(|live| live.calling_window),
        Some(expected)
    );
    proxy.armed.store(true, Ordering::Release);
    let mut calls = JoinSet::new();
    let result = async {
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        let authority = co_context(
            &handle,
            &device,
            &normal,
            &value,
            Arc::clone(&progress),
            Duration::from_millis(1_500),
        )?;
        let owner = Arc::clone(&handle);
        calls.spawn(async move { owner.write_point(device, normal, &value, authority).await });
        timeout(Duration::from_secs(2), proxy.seen.notified()).await?;
        if expected == 1 {
            time::sleep(Duration::from_millis(1_400)).await;
            assert_eq!(proxy.health_reads_after_request.load(Ordering::Acquire), 0);
        } else {
            timeout(Duration::from_millis(1_800), async {
                while proxy.health_reads_after_request.load(Ordering::Acquire) == 0 {
                    time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .context("the second calling slot did not admit RCB health Read")?;
        }
        assert_eq!(progress.released.load(Ordering::Acquire), 0);
        let joined = timeout(Duration::from_secs(5), calls.join_next())
            .await?
            .context("window matrix Cancel caller did not finish")?;
        assert!(matches!(
            joined?,
            Err(DriverError::Timeout(_)) | Ok(ControlOutcome::SentWithoutConfirmation { .. })
        ));
        timeout(Duration::from_secs(5), async {
            while progress.released.load(Ordering::Acquire) == 0 {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        if expected == 1 {
            timeout(Duration::from_secs(2), async {
                while proxy.health_reads_after_request.load(Ordering::Acquire) == 0 {
                    time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .context("single-slot RCB health did not resume after Cancel evidence")?;
        }
        assert_eq!(proxy.delayed.load(Ordering::Acquire), 1);
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    proxy.stop().await;
    calls.shutdown().await;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external operate-many peer with URCB and delayed Select response"]
async fn reference_peer_report_mode_reserves_the_next_control_phase_during_select(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("delayed Select report peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(
        address,
        ProxyFault::DelaySelect(Duration::from_millis(2_500)),
    )
    .await?;
    let mut fixture = operate_many_report_context(proxy.port, control_health_limits())?;
    let previous = Arc::clone(&fixture.context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("delayed Select report channel"))?;
    let mut connection_policy = previous.connection_policy.clone();
    connection_policy.read_timeout_ms = 4_000;
    fixture.context.runtime_channel = Arc::new(MmsChannel {
        id: previous.id,
        name: previous.name.clone(),
        driver_id: previous.driver_id,
        collection_type: previous.collection_type,
        report_type: previous.report_type,
        period: previous.period,
        status: previous.status,
        connection_policy,
        config: previous.config.clone(),
    });
    let device = Arc::clone(fixture.context.devices.first().context("report device")?);
    let normal = Arc::clone(&fixture.points[1]);
    let (_, task, handle) = ready(fixture.context).await?;
    proxy.armed.store(true, Ordering::Release);
    let mut calls = JoinSet::new();
    let result = async {
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        let authority = co_context(
            &handle,
            &device,
            &normal,
            &value,
            Arc::clone(&progress),
            Duration::from_secs(6),
        )?;
        let owner = Arc::clone(&handle);
        calls.spawn(async move { owner.write_point(device, normal, &value, authority).await });
        timeout(Duration::from_secs(2), proxy.seen.notified()).await?;
        time::sleep(Duration::from_millis(1_200)).await;
        assert_eq!(proxy.delayed.load(Ordering::Acquire), 1);
        assert_eq!(proxy.health_reads_after_request.load(Ordering::Acquire), 0);
        assert_eq!(progress.released.load(Ordering::Acquire), 0);
        let joined = timeout(Duration::from_secs(7), calls.join_next())
            .await?
            .context("delayed Select control did not finish")?;
        let outcome = joined??;
        assert!(
            matches!(
                outcome,
                ControlOutcome::ServiceAccepted { .. } | ControlOutcome::ProtocolRejected { .. }
            ),
            "delayed Select control returned {outcome:?}"
        );
        assert_eq!(
            *progress
                .phases
                .lock()
                .map_err(|_| anyhow!("delayed Select phase audit poisoned"))?,
            [
                ControlSendPhase::Select,
                ControlSendPhase::Operate,
                ControlSendPhase::Cancel,
            ]
        );
        assert_eq!(progress.released.load(Ordering::Acquire), 1);
        timeout(Duration::from_secs(2), async {
            while proxy.health_reads_after_request.load(Ordering::Acquire) == 0 {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("RCB health Read did not resume after the control completed")?;
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    proxy.stop().await;
    calls.shutdown().await;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external operate-many peer with URCB and two delayed Cancel responses"]
async fn reference_peer_report_mode_keeps_two_late_cancel_owners_distinct() -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("multi-Cancel report peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(
        address,
        ProxyFault::DelayCancel(Duration::from_millis(2_500)),
    )
    .await?;
    let fixture = operate_many_report_context(proxy.port, control_health_limits())?;
    let device = Arc::clone(fixture.context.devices.first().context("report device")?);
    let normal = Arc::clone(&fixture.points[1]);
    let enhanced = Arc::clone(&fixture.points[3]);
    let (_, task, handle) = ready(fixture.context).await?;
    let result = verify_distinct_late_cancels(&handle, device, normal, enhanced, &proxy).await;
    task.stop().await?;
    proxy.stop().await;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 operate-many peer with URCB"]
async fn reference_peer_report_mode_closes_after_cancel_evidence_window() -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_OPERATE_MANY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("expired report Cancel peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(
        address,
        ProxyFault::DelayCancel(Duration::from_millis(2_500)),
    )
    .await?;
    let mut limits = control_health_limits();
    limits.control_evidence_grace_ms = 500;
    let fixture = operate_many_report_context(proxy.port, limits)?;
    let point = Arc::clone(&fixture.points[1]);
    let device = Arc::clone(fixture.context.devices.first().context("report device")?);
    let (_, task, handle) = ready(fixture.context).await?;
    proxy.armed.store(true, Ordering::Release);
    let result = async {
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        let authority = co_context(
            &handle,
            &device,
            &point,
            &value,
            Arc::clone(&progress),
            Duration::from_millis(1_500),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(&point), &value, authority)
            .await;
        assert!(matches!(
            outcome,
            Err(DriverError::Timeout(_)) | Ok(ControlOutcome::SentWithoutConfirmation { .. })
        ));
        timeout(Duration::from_secs(2), proxy.seen.notified()).await?;
        time::sleep(Duration::from_secs(3)).await;
        assert_eq!(proxy.delayed.load(Ordering::Acquire), 1);
        assert_eq!(progress.released.load(Ordering::Acquire), 0);
        assert_eq!(progress.cancelled.load(Ordering::Acquire), 0);
        assert_eq!(
            *progress
                .phases
                .lock()
                .map_err(|_| anyhow!("phases poisoned"))?,
            [
                ControlSendPhase::Select,
                ControlSendPhase::Operate,
                ControlSendPhase::Cancel,
            ]
        );
        assert!(handle.live.load().is_none());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    proxy.stop().await;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 operate-many peer rejecting Cancel during Operate with URCB"]
async fn reference_peer_report_mode_negative_cancel_keeps_occupancy() -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_CANCEL_REJECT_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("negative report Cancel peer must be loopback"));
    }
    let fixture = operate_many_report_context(address.port(), control_health_limits())?;
    let point = Arc::clone(&fixture.points[1]);
    let device = Arc::clone(fixture.context.devices.first().context("report device")?);
    let (_, task, handle) = ready(fixture.context).await?;
    let result = async {
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        let authority = co_context(
            &handle,
            &device,
            &point,
            &value,
            Arc::clone(&progress),
            Duration::from_secs(6),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(&point), &value, authority)
            .await?;
        assert!(
            matches!(outcome, ControlOutcome::Indeterminate { .. }),
            "negative report Cancel returned {outcome:?}"
        );
        assert_eq!(progress.released.load(Ordering::Acquire), 0);
        assert_eq!(
            progress
                .retained
                .lock()
                .map_err(|_| anyhow!("retained result poisoned"))?
                .len(),
            1
        );
        assert_eq!(
            *progress
                .phases
                .lock()
                .map_err(|_| anyhow!("phases poisoned"))?,
            [
                ControlSendPhase::Select,
                ControlSendPhase::Operate,
                ControlSendPhase::Cancel,
            ]
        );
        time::sleep(Duration::from_secs(3)).await;
        assert_eq!(progress.released.load(Ordering::Acquire), 0);
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit negative-Cancel URCB peer and a protocol-order fault proxy"]
async fn reference_peer_report_mode_reversed_cancel_diagnostic_keeps_occupancy() -> AnyhowResult<()>
{
    let address: SocketAddr = env::var("NG_IEC61850_CANCEL_REORDER_REPORT_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("reordered report Cancel peer must be loopback"));
    }
    let proxy = DelayedResponseProxy::start(address, ProxyFault::ReverseCancelDiagnostic).await?;
    let fixture = operate_many_report_context(proxy.port, control_health_limits())?;
    let point = Arc::clone(&fixture.points[1]);
    let device = Arc::clone(fixture.context.devices.first().context("report device")?);
    let (_, task, handle) = ready(fixture.context).await?;
    proxy.armed.store(true, Ordering::Release);
    let result = async {
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        let authority = co_context(
            &handle,
            &device,
            &point,
            &value,
            Arc::clone(&progress),
            Duration::from_secs(6),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(&point), &value, authority)
            .await?;
        assert!(
            matches!(outcome, ControlOutcome::Indeterminate { .. }),
            "reversed report Cancel diagnosis returned {outcome:?}"
        );
        timeout(Duration::from_secs(2), proxy.seen.notified()).await?;
        assert_eq!(proxy.delayed.load(Ordering::Acquire), 1);
        timeout(Duration::from_secs(2), async {
            while handle.live.load().is_some() {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("out-of-order report Cancel diagnosis did not close its association")?;
        assert_eq!(progress.released.load(Ordering::Acquire), 0);
        assert_eq!(
            progress
                .retained
                .lock()
                .map_err(|_| anyhow!("retained result poisoned"))?
                .len(),
            1
        );
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    proxy.stop().await;
    result
}

struct ControlReportFixture {
    context: SouthwardInitContext,
    ingress: Arc<Ingress>,
    points: Vec<Arc<dyn RuntimePoint>>,
}

fn control_health_limits() -> Limits {
    Limits {
        report_health_interval_ms: 1_000,
        ..Limits::default()
    }
}

fn operate_many_report_context(port: u16, limits: Limits) -> AnyhowResult<ControlReportFixture> {
    let mut fixture = control_report_context(port, limits)?;
    for (index, model) in [(1, 2u8), (3, 4u8)] {
        let mut point = control_point(
            40 + i32::from(model),
            format!("simpleIOGenericIO/GGIO1.SPCSO{model}"),
            model,
        )?;
        Arc::get_mut(&mut point)
            .context("unique operate-many report point")?
            .config
            .sbo_class = Some(SboClass::OperateMany);
        let point: Arc<dyn RuntimePoint> = point;
        fixture.points[index] = Arc::clone(&point);
        fixture
            .context
            .points_by_device
            .get_mut(&2)
            .context("operate-many report device")?[index + 1] = point;
    }
    Ok(fixture)
}

fn control_report_context(port: u16, limits: Limits) -> AnyhowResult<ControlReportFixture> {
    let (mut context, _, ingress) = fixture(port, Vec::new())?;
    let device: Arc<dyn RuntimeDevice> = Arc::new(Device {
        id: 2,
        channel_id: 1,
        name: "control report peer".into(),
        kind: "independent-ied".into(),
        logical_device: Arc::from("simpleIOGenericIO"),
        status: Status::Enabled,
    });
    context.devices = vec![device];
    let read_config = ReadPointConfig {
        object_reference: "simpleIOGenericIO/GGIO1.SPCSO1".into(),
        functional_constraint: "ST".into(),
        value_path: vec![PathStep::Component("stVal".into())],
        quality_path: None,
        time_path: None,
    };
    let root = read_config.validate()?;
    let source_id = read_config.source_id(&root)?;
    let observation: Arc<dyn RuntimePoint> = Arc::new(Point {
        writer: None,
        id: 3,
        device_id: 2,
        name: "control status".into(),
        key: Arc::from("control-status"),
        kind: DataPointType::Telemetry,
        data_type: DataType::Boolean,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        config: read_config,
        root,
        source_id,
    });
    let controls = (1..=4)
        .map(|model| {
            control_point(
                40 + i32::from(model),
                format!("simpleIOGenericIO/GGIO1.SPCSO{model}"),
                model,
            )
            .map(|point| point as Arc<dyn RuntimePoint>)
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    let mut configured = vec![observation];
    configured.extend(controls.iter().cloned());
    context.points_by_device = HashMap::from([(2, configured)]);
    let previous = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("control report channel"))?;
    let mut config = previous.config.clone();
    config.limits = limits;
    let reference = |item: &str| MmsReference {
        domain: "simpleIOGenericIO".into(),
        item: item.into(),
    };
    config.report_sources = vec![ReportSource {
        rcb: reference("LLN0$RP$ControlEventsRCB01"),
        kind: ReportKind::Unbuffered,
        report_id: "ControlEvents".into(),
        data_set: reference("LLN0$ControlEvents"),
        conf_rev: 1,
        reservation: ReservationPolicy::UrUnreserved,
        members: [
            "GGIO1$ST$SPCSO1$stVal",
            "GGIO1$ST$SPCSO2$stVal",
            "GGIO1$ST$SPCSO3$stVal",
            "GGIO1$ST$SPCSO4$stVal",
            "GGIO1$ST$SPCSO5$stVal",
            "GGIO1$ST$SPCSO6$stVal",
            "GGIO1$ST$SPCSO7$stVal",
            "GGIO1$ST$SPCSO8$stVal",
            "GGIO1$ST$SPCSO9$stVal",
            "GGIO1$ST$SPCSO2$stSeld",
            "GGIO1$OR$SPCSO2$opRcvd",
            "GGIO1$OR$SPCSO2$opOk",
        ]
        .into_iter()
        .map(reference)
        .map(|variable| ReportMember {
            variable,
            selection: Vec::new(),
        })
        .collect(),
        points: vec![ReportPoint {
            point_id: 3,
            value_member: 0,
            quality_member: None,
            time_member: None,
        }],
    }];
    context.runtime_channel = Arc::new(MmsChannel {
        id: previous.id,
        name: previous.name.clone(),
        driver_id: previous.driver_id,
        collection_type: CollectionType::Report,
        report_type: previous.report_type,
        period: None,
        status: previous.status,
        connection_policy: previous.connection_policy.clone(),
        config,
    });
    Ok(ControlReportFixture {
        context,
        ingress,
        points: controls,
    })
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 control server with URCB"]
async fn reference_peer_selection_rejection_preserves_diagnosis_and_the_live_report_association(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_CONTROL_SELECT_REJECTED_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("selection rejection peer must be loopback"));
    }
    let ControlReportFixture {
        context,
        ingress,
        points,
    } = control_report_context(address.port(), control_health_limits())?;
    let device = Arc::clone(context.devices.first().context("control report device")?);
    let (_, task, handle) = ready(context).await?;
    let association = handle
        .live
        .load_full()
        .context("initial control association")?;
    let baseline_patches = ingress
        .patches
        .lock()
        .map_err(|_| anyhow!("patches poisoned"))?
        .len();
    let result = async {
        for _ in 0..2 {
            let value = NGValue::Boolean(false);
            let progress = Arc::new(CoProgress::default());
            let authority = co_context(
                &handle,
                &device,
                &points[3],
                &value,
                Arc::clone(&progress),
                Duration::from_secs(6),
            )?;
            let outcome = handle
                .write_point(
                    Arc::clone(&device),
                    Arc::clone(&points[3]),
                    &value,
                    authority,
                )
                .await?;
            let ControlOutcome::ProtocolRejected { evidence } = outcome else {
                return Err(anyhow!(
                    "rejected SBOw did not retain a definitive service rejection"
                ));
            };
            assert_eq!(evidence["selectionDiagnosis"], serde_json::json!([3, 10]));
            assert!(evidence["operateDiagnosis"].is_null());
            assert!(evidence["cancelDiagnosis"].is_null());
            assert_eq!(
                *progress
                    .phases
                    .lock()
                    .map_err(|_| anyhow!("phases poisoned"))?,
                [ControlSendPhase::SelectWithValue]
            );
            assert_eq!(progress.selected.load(Ordering::Acquire), 0);
            assert_eq!(progress.accepted.load(Ordering::Acquire), 0);
            assert!(progress
                .terminated
                .lock()
                .map_err(|_| anyhow!("termination poisoned"))?
                .is_empty());
            let live = handle.live.load();
            assert!(live
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &association)));
        }
        for (point, requested, enhanced) in [
            (&points[3], true, true),
            (&points[0], false, false),
            (&points[0], true, false),
        ] {
            let value = NGValue::Boolean(requested);
            let progress = Arc::new(CoProgress::default());
            let authority = co_context(
                &handle,
                &device,
                point,
                &value,
                Arc::clone(&progress),
                Duration::from_secs(6),
            )?;
            let outcome = handle
                .write_point(Arc::clone(&device), Arc::clone(point), &value, authority)
                .await?;
            assert!(matches!(
                (enhanced, outcome),
                (true, ControlOutcome::ProtocolSucceeded { .. })
                    | (false, ControlOutcome::ServiceAccepted { .. })
            ));
            let live = handle.live.load();
            assert!(live
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &association)));
        }
        timeout(Duration::from_secs(3), async {
            loop {
                if ingress
                    .patches
                    .lock()
                    .map_err(|_| anyhow!("patches poisoned"))?
                    .iter()
                    .skip(baseline_patches)
                    .any(|patch| patch.point_id == 3 && patch.value == Some(NGValue::Boolean(true)))
                {
                    return Ok::<(), AnyhowError>(());
                }
                ingress.changed.notified().await;
            }
        })
        .await??;
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 control server with URCB"]
async fn reference_peer_product_co_interleaves_with_its_live_rcb() -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_CONTROL_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("control report peer must be loopback"));
    }
    let ControlReportFixture {
        context,
        ingress,
        points,
    } = control_report_context(address.port(), Limits::default())?;
    let device = Arc::clone(context.devices.first().context("control report device")?);
    let (_, task, handle) = ready(context).await?;
    let result = async {
        for (point, requested, enhanced) in [
            (&points[0], false, false),
            (&points[0], true, false),
            (&points[2], true, true),
        ] {
            let value = NGValue::Boolean(requested);
            let progress = Arc::new(CoProgress::default());
            let authority = co_context(
                &handle,
                &device,
                point,
                &value,
                Arc::clone(&progress),
                Duration::from_secs(6),
            )?;
            let outcome = handle
                .write_point(Arc::clone(&device), Arc::clone(point), &value, authority)
                .await?;
            assert!(matches!(
                (enhanced, outcome),
                (false, ControlOutcome::ServiceAccepted { .. })
                    | (true, ControlOutcome::ProtocolSucceeded { .. })
            ));
            assert!(handle.live.load().is_some());
        }
        timeout(Duration::from_secs(3), async {
            loop {
                if ingress
                    .patches
                    .lock()
                    .map_err(|_| anyhow!("patches poisoned"))?
                    .iter()
                    .any(|patch| patch.point_id == 3 && patch.value == Some(NGValue::Boolean(true)))
                {
                    return Ok::<(), AnyhowError>(());
                }
                ingress.changed.notified().await;
            }
        })
        .await??;
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external control peer with delayed termination"]
async fn reference_peer_product_co_health_continues_during_durable_acceptance() -> AnyhowResult<()>
{
    let address: SocketAddr = env::var("NG_IEC61850_CONTROL_DELAYED_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("delayed control report peer must be loopback"));
    }
    let ControlReportFixture {
        context, points, ..
    } = control_report_context(address.port(), control_health_limits())?;
    let device = Arc::clone(context.devices.first().context("durable control device")?);
    let (_, task, handle) = ready(context).await?;
    let result = async {
        let point = &points[2];
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        progress.acceptance_delay_ms.store(3_000, Ordering::Release);
        let authority = co_context(
            &handle,
            &device,
            point,
            &value,
            Arc::clone(&progress),
            Duration::from_secs(6),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(point), &value, authority)
            .await?;
        assert!(matches!(outcome, ControlOutcome::ProtocolSucceeded { .. }));
        assert_eq!(progress.accepted.load(Ordering::Acquire), 1);
        assert_eq!(
            *progress
                .terminated
                .lock()
                .map_err(|_| anyhow!("termination poisoned"))?,
            [true]
        );
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external control peer with delayed termination"]
async fn reference_peer_product_co_keeps_rcb_health_during_delayed_termination() -> AnyhowResult<()>
{
    let address: SocketAddr = env::var("NG_IEC61850_CONTROL_DELAYED_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("delayed control report peer must be loopback"));
    }
    let ControlReportFixture {
        context, points, ..
    } = control_report_context(address.port(), control_health_limits())?;
    let device = Arc::clone(context.devices.first().context("delayed control device")?);
    let (_, task, handle) = ready(context).await?;
    let result = async {
        let point = &points[2];
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        let authority = co_context(
            &handle,
            &device,
            point,
            &value,
            Arc::clone(&progress),
            Duration::from_secs(6),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(point), &value, authority)
            .await?;
        assert!(matches!(outcome, ControlOutcome::ProtocolSucceeded { .. }));
        assert_eq!(progress.accepted.load(Ordering::Acquire), 1);
        assert_eq!(
            *progress
                .terminated
                .lock()
                .map_err(|_| anyhow!("termination poisoned"))?,
            [true]
        );
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external control peer with delayed termination"]
async fn reference_peer_product_co_retains_late_termination_after_caller_deadline(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_CONTROL_DELAYED_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("delayed control report peer must be loopback"));
    }
    let mut limits = control_health_limits();
    limits.retired_response_grace_ms = 1;
    limits.control_evidence_grace_ms = 5_000;
    let ControlReportFixture {
        context, points, ..
    } = control_report_context(address.port(), limits)?;
    let device = Arc::clone(context.devices.first().context("late control device")?);
    let (_, task, handle) = ready(context).await?;
    let result = async {
        let point = &points[2];
        let value = NGValue::Boolean(true);
        let progress = Arc::new(CoProgress::default());
        let authority = co_context(
            &handle,
            &device,
            point,
            &value,
            Arc::clone(&progress),
            Duration::from_secs(1),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(point), &value, authority)
            .await;
        assert!(matches!(
            outcome,
            Err(DriverError::Timeout(_)) | Ok(ControlOutcome::SentWithoutConfirmation { .. })
        ));
        timeout(Duration::from_secs(5), async {
            loop {
                let terminations = progress
                    .terminated
                    .lock()
                    .map_err(|_| anyhow!("termination poisoned"))?
                    .clone();
                if terminations == [true] {
                    return Ok::<(), AnyhowError>(());
                }
                time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        assert_eq!(progress.accepted.load(Ordering::Acquire), 1);
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external control peer with delayed negative termination"]
async fn reference_peer_product_co_retains_negative_late_termination_after_caller_deadline(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_CONTROL_DELAYED_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("delayed control report peer must be loopback"));
    }
    let mut limits = control_health_limits();
    limits.retired_response_grace_ms = 1;
    limits.control_evidence_grace_ms = 5_000;
    let ControlReportFixture {
        context, points, ..
    } = control_report_context(address.port(), limits)?;
    let device = Arc::clone(
        context
            .devices
            .first()
            .context("negative late control device")?,
    );
    let (_, task, handle) = ready(context).await?;
    let result = async {
        let point = &points[3];
        let value = NGValue::Boolean(false);
        let progress = Arc::new(CoProgress::default());
        let authority = co_context(
            &handle,
            &device,
            point,
            &value,
            Arc::clone(&progress),
            Duration::from_secs(1),
        )?;
        let outcome = handle
            .write_point(Arc::clone(&device), Arc::clone(point), &value, authority)
            .await;
        assert!(matches!(
            outcome,
            Err(DriverError::Timeout(_)) | Ok(ControlOutcome::SentWithoutConfirmation { .. })
        ));
        timeout(Duration::from_secs(5), async {
            loop {
                let terminations = progress
                    .terminated
                    .lock()
                    .map_err(|_| anyhow!("termination poisoned"))?
                    .clone();
                if terminations == [false] {
                    return Ok::<(), AnyhowError>(());
                }
                time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        assert_eq!(progress.selected.load(Ordering::Acquire), 1);
        assert_eq!(progress.accepted.load(Ordering::Acquire), 1);
        assert!(handle.live.load().is_some());
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

fn parameter_context(
    handle: &MmsHandle,
    device: &Arc<dyn RuntimeDevice>,
    point: &Arc<dyn RuntimePoint>,
    value: &NGValue,
    progress: Arc<ParameterProgress>,
) -> AnyhowResult<ControlContext> {
    let authority_id = PhysicalAuthorityId::try_from(Uuid::from_u128(1))?;
    let binding = handle.resolve_control_binding(
        authority_id,
        ControlBindingRequest::Point {
            device: device.as_ref(),
            point: point.as_ref(),
            value,
        },
    )?;
    // Reuse the passed fixture handle's original domain; no replacement root.
    let receiving = Shared::try_new(&handle.pending_ingress, || {
        DataLease::from(ByteLease::new(handle.pending_ingress.clone()))
    })?;
    Ok(ControlContext::new(
        ControlIdentity {
            operation_id: Uuid::from_u128(2).try_into().expect("fixture operation"),
            principal: Arc::from("user:lab"),
            scope: Arc::from("iec61850.parameter"),
            idempotency_key: "lab-intent".parse().expect("fixture key"),
        },
        ControlTarget {
            channel_id: 1i32.try_into().expect("valid fixture channel_id"),
            device_id: 2i32.try_into().expect("valid fixture device_id"),
            binding,
            authority_binding_revision: 1u64
                .try_into()
                .expect("valid fixture authority_binding_revision"),
            configuration_revision: 1u64
                .try_into()
                .expect("valid fixture configuration_revision"),
            generation: GENERATION,
        },
        Instant::now() + Duration::from_secs(3),
        CancellationToken::new(),
        progress as Arc<dyn ControlProgress>,
        receiving,
    ))
}

fn co_context(
    handle: &MmsHandle,
    device: &Arc<dyn RuntimeDevice>,
    point: &Arc<dyn RuntimePoint>,
    value: &NGValue,
    progress: Arc<CoProgress>,
    timeout: Duration,
) -> AnyhowResult<ControlContext> {
    let authority_id = PhysicalAuthorityId::try_from(Uuid::from_u128(1))?;
    let binding = handle.resolve_control_binding(
        authority_id,
        ControlBindingRequest::Point {
            device: device.as_ref(),
            point: point.as_ref(),
            value,
        },
    )?;
    // Reuse the passed fixture handle's original domain; no replacement root.
    let receiving = Shared::try_new(&handle.pending_ingress, || {
        DataLease::from(ByteLease::new(handle.pending_ingress.clone()))
    })?;
    Ok(ControlContext::new(
        ControlIdentity {
            operation_id: Uuid::new_v4().try_into().expect("fixture operation"),
            principal: Arc::from("user:lab"),
            scope: Arc::from("iec61850.co"),
            idempotency_key: "lab-co-intent".parse().expect("fixture key"),
        },
        ControlTarget {
            channel_id: 1i32.try_into().expect("valid fixture channel_id"),
            device_id: 2i32.try_into().expect("valid fixture device_id"),
            binding,
            authority_binding_revision: 1u64
                .try_into()
                .expect("valid fixture authority_binding_revision"),
            configuration_revision: 1u64
                .try_into()
                .expect("valid fixture configuration_revision"),
            generation: GENERATION,
        },
        Instant::now() + timeout,
        CancellationToken::new(),
        progress as Arc<dyn ControlProgress>,
        receiving,
    ))
}

#[tokio::test]
async fn parameter_queue_byte_budget_rejects_before_durable_dispatch() -> AnyhowResult<()> {
    let (mut context, _, ingress) = fixture(102, vec![parameter_read_point()?])?;
    let device = Arc::clone(context.devices.first().context("IEC parameter device")?);
    let writable = parameter_write_point()?;
    context
        .points_by_device
        .get_mut(&device.id())
        .context("IEC parameter catalog")?
        .push(Arc::clone(&writable));
    let channel = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("IEC parameter channel"))?;
    let catalog = Arc::new(MmsCatalog::new(&context, &channel)?);
    let handle = MmsHandle::new(channel, catalog, ingress, context.pending_ingress.clone());
    handle.live.store(Some(Arc::new(Live {
        generation: GENERATION,
        calling_window: 1,
        send_bound: 65536,
        receive_bound: 65536,
        tx: mpsc::channel(1).0,
        control_tx: mpsc::channel(1).0,
        controls: Arc::new(BTreeMap::new()),
        control_bytes: Arc::new(Semaphore::new(0)),
        control_count: Arc::new(Semaphore::new(1)),
        cancel: CancellationToken::new(),
        quota: Arc::new(Semaphore::new(1)),
        result_bytes: Arc::new(Semaphore::new(1024)),
    })));
    let value = NGValue::Int32(1);
    let progress = Arc::new(ParameterProgress::default());
    let authority = parameter_context(&handle, &device, &writable, &value, Arc::clone(&progress))?;
    assert!(matches!(
        handle
            .write_point(device, writable, &value, authority)
            .await,
        Err(DriverError::ServiceUnavailable)
    ));
    assert_eq!(progress.grants.load(Ordering::Acquire), 0);
    Ok(())
}

#[tokio::test]
async fn control_count_budget_remains_charged_until_a_caller_ended_job_is_drained(
) -> AnyhowResult<()> {
    let (mut context, _, ingress) = fixture(102, vec![parameter_read_point()?])?;
    let device = Arc::clone(context.devices.first().context("bounded control device")?);
    let writable = parameter_write_point()?;
    context
        .points_by_device
        .get_mut(&device.id())
        .context("bounded control catalog")?
        .push(Arc::clone(&writable));
    let channel = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("bounded control channel type changed"))?;
    let catalog = Arc::new(MmsCatalog::new(&context, &channel)?);
    let handle = Arc::new(MmsHandle::new(
        channel,
        catalog,
        ingress,
        context.pending_ingress.clone(),
    ));
    let (control_tx, mut controls) = mpsc::channel(1);
    let count = Arc::new(Semaphore::new(1));
    handle.live.store(Some(Arc::new(Live {
        generation: GENERATION,
        calling_window: 1,
        send_bound: 65536,
        receive_bound: 65536,
        tx: mpsc::channel(1).0,
        control_tx,
        controls: Arc::new(BTreeMap::new()),
        control_bytes: Arc::new(Semaphore::new(4096)),
        control_count: Arc::clone(&count),
        cancel: CancellationToken::new(),
        quota: Arc::new(Semaphore::new(1)),
        result_bytes: Arc::new(Semaphore::new(1024)),
    })));
    let value = NGValue::Int32(1);
    let first_progress = Arc::new(ParameterProgress::default());
    let first_authority = parameter_context(
        &handle,
        &device,
        &writable,
        &value,
        Arc::clone(&first_progress),
    )?;
    let first_handle = Arc::clone(&handle);
    let first_device = Arc::clone(&device);
    let first_point = Arc::clone(&writable);
    let first_value = value.clone();
    let first = tokio::spawn(async move {
        timeout(
            Duration::from_millis(50),
            first_handle.write_point(first_device, first_point, &first_value, first_authority),
        )
        .await
    });
    let queued = timeout(Duration::from_secs(1), controls.recv())
        .await?
        .context("first control was not admitted to the bounded queue")?;
    assert_eq!(count.available_permits(), 0);
    let second_progress = Arc::new(ParameterProgress::default());
    let second_authority = parameter_context(
        &handle,
        &device,
        &writable,
        &value,
        Arc::clone(&second_progress),
    )?;
    assert!(matches!(
        handle
            .write_point(
                Arc::clone(&device),
                Arc::clone(&writable),
                &value,
                second_authority
            )
            .await,
        Err(DriverError::ServiceUnavailable)
    ));
    assert!(first.await?.is_err());
    assert!(queued.reply.is_closed());
    assert_eq!(count.available_permits(), 0);
    assert_eq!(first_progress.grants.load(Ordering::Acquire), 0);
    assert_eq!(second_progress.grants.load(Ordering::Acquire), 0);
    drop(queued);
    assert_eq!(count.available_permits(), 1);
    Ok(())
}

fn fixture(
    port: u16,
    points: Vec<Arc<Point>>,
) -> AnyhowResult<(SouthwardInitContext, Vec<CollectItem>, Arc<Ingress>)> {
    let channel = Arc::new(MmsChannel {
        id: 1,
        name: "peer".into(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Always,
        period: Some(1000),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy {
            connect_timeout_ms: 5000,
            read_timeout_ms: 1000,
            ..ConnectionPolicy::default()
        },
        config: configuration(port)?,
    });
    let device: Arc<dyn RuntimeDevice> = Arc::new(Device {
        id: 2,
        channel_id: 1,
        name: "IED".into(),
        kind: "ied".into(),
        logical_device: Arc::from("SampleIEDDevice1"),
        status: Status::Enabled,
    });
    let points = points
        .into_iter()
        .map(|point| point as Arc<dyn RuntimePoint>)
        .collect::<Vec<_>>();
    let items = vec![(Arc::clone(&device), Arc::from(points.clone()))];
    let ingress = Arc::new(Ingress::default());
    Ok((
        {
            let allocation_budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(
                    root.checked_add(256 * 1024 * 1024)
                        .expect("test quota total"),
                )
                .expect("test budget admission")
            };
            SouthwardInitContext {
                installation_root: InstallationRoot::new(
                    &env::current_dir().expect("test launch directory"),
                    &allocation_budget,
                )
                .expect("admitted test installation root"),
                model_budget: allocation_budget.clone(),
                allocation_budget,
                pending_ingress: {
                    let root = ByteBudget::control_bytes().expect("test root layout");
                    ByteBudget::try_new(
                        root.checked_add(64 * 1024 * 1024)
                            .expect("test quota total"),
                    )
                    .expect("test budget admission")
                },
                prepared: None,
                revocations: Arc::new(revocation::Unavailable),
                ethernet_captures: EthernetCaptureRegistry::new(16, 64 * 1024 * 1024)
                    .expect("valid test Ethernet interface registry"),
                devices: vec![device],
                points_by_device: HashMap::from([(2, points)]),
                runtime_channel: channel,
                ingress: Arc::clone(&ingress) as Arc<dyn SampleIngress>,
                channel_id: 1,
                transport_meter: Arc::new(NoopSouthwardTransportMeter),
                observer_factory: Arc::new(NoopObserverFactory),
            }
        },
        items,
        ingress,
    ))
}

#[tokio::test]
async fn logical_devices_are_independent_collector_groups_and_unready_profile_is_serial(
) -> AnyhowResult<()> {
    let (ctx, items, ingress) = fixture(102, vec![point(3, DataType::Binary, false)?])?;
    let channel = Arc::clone(&ctx.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    let catalog = Arc::new(MmsCatalog::new(&ctx, &channel)?);
    let handle = MmsHandle::new(
        channel,
        catalog,
        Arc::clone(&ingress) as Arc<dyn SampleIngress>,
        ctx.pending_ingress.clone(),
    );
    assert!(handle.collection_group_key(items[0].0.as_ref()).is_none());
    assert_eq!(handle.collector_concurrency_profile().get(), 1);
    let connector = MmsConnector::new(ctx).await?;
    assert_eq!(connector.collector_concurrency_profile_hint().get(), 1);
    Ok(())
}

#[test]
fn unsupported_protocol_modes_and_control_side_effect_reads_are_rejected() -> AnyhowResult<()> {
    let mut dns = configuration(102)?;
    dns.transport = Transport::Tcp {
        host: "ied.example.test".into(),
        port: 102,
    };
    assert!(matches!(
        dns.validate(CollectionType::Collection),
        Err(DriverError::ConfigurationError(_))
    ));
    let mut cfg = serde_json::to_value(configuration(102)?)?;
    for mode in ["poll", "report", "auto", "goose"] {
        cfg["mode"] = mode.into();
        assert!(serde_json::from_value::<MmsConfig>(cfg.clone()).is_err());
    }
    cfg.as_object_mut()
        .context("channel config object")?
        .remove("mode");
    assert!(serde_json::from_value::<MmsConfig>(cfg.clone())?
        .validate(CollectionType::Report)
        .is_err());

    cfg["edition"] = "ed2".into();
    assert!(serde_json::from_value::<MmsConfig>(cfg.clone()).is_err());
    cfg.as_object_mut()
        .context("channel config object")?
        .remove("edition");
    cfg["limits"]["maxOutstandingRequests"] = 0.into();
    assert!(serde_json::from_value::<MmsConfig>(cfg.clone())?
        .validate(CollectionType::Collection)
        .is_err());
    cfg["limits"]["maxOutstandingRequests"] = 17.into();
    assert!(serde_json::from_value::<MmsConfig>(cfg.clone())?
        .validate(CollectionType::Collection)
        .is_err());
    cfg["limits"]["maxOutstandingRequests"] = 2.into();
    cfg["limits"]["retiredResponseGraceMs"] = 0.into();
    assert!(serde_json::from_value::<MmsConfig>(cfg.clone())?
        .validate(CollectionType::Collection)
        .is_err());
    cfg["limits"]["retiredResponseGraceMs"] = 5000.into();
    cfg["limits"]["controlEvidenceGraceMs"] = 0.into();
    assert!(serde_json::from_value::<MmsConfig>(cfg.clone())?
        .validate(CollectionType::Collection)
        .is_err());
    cfg["limits"]["controlEvidenceGraceMs"] = 5000.into();
    cfg["transport"]["kind"] = "tls".into();
    assert!(serde_json::from_value::<MmsConfig>(cfg).is_err());
    let mut point = point(3, DataType::Binary, false)?.config.clone();
    point.functional_constraint = "CO".into();
    assert!(matches!(
        point.validate(),
        Err(DriverError::ConfigurationError(_))
    ));
    point.functional_constraint = "ST".into();
    point.object_reference = "IED/LN.DO[1]".into();
    assert!(matches!(
        point.validate(),
        Err(DriverError::ConfigurationError(_))
    ));
    Ok(())
}

#[test]
fn point_purpose_is_explicit_and_write_targets_have_separate_iec_semantics() -> AnyhowResult<()> {
    let legacy_shape = serde_json::json!({
        "objectReference":"SampleIEDDevice1/LLN0.Mod",
        "functionalConstraint":"ST",
        "valuePath":["stVal"]
    });
    assert!(serde_json::from_value::<PointConfig>(legacy_shape).is_err());
    let read: PointConfig = serde_json::from_value(serde_json::json!({
        "kind":"read",
        "configuration":{
            "objectReference":"SampleIEDDevice1/LLN0.Mod",
            "functionalConstraint":"ST",
            "valuePath":["stVal"]
        }
    }))?;
    let PointConfig::Read(read) = read else {
        return Err(anyhow!("read point was decoded as another purpose"));
    };
    assert_eq!(read.validate()?.item.as_ref(), "LLN0$ST$Mod");

    let parameter: PointConfig = serde_json::from_value(serde_json::json!({
        "kind":"parameterWrite",
        "configuration":{
            "objectReference":"SampleIEDDevice1/LLN0.Mod.setVal",
            "functionalConstraint":"SP"
        }
    }))?;
    let PointConfig::ParameterWrite(parameter) = parameter else {
        return Err(anyhow!("parameter was decoded as another purpose"));
    };
    assert_eq!(parameter.validate()?.item.as_ref(), "LLN0$SP$Mod$setVal");
    let mut invalid = parameter.clone();
    invalid.functional_constraint = "ST".into();
    assert!(invalid.validate().is_err());
    invalid.functional_constraint = "SP".into();
    invalid.object_reference = "SampleIEDDevice1/LLN0.Mod.stVal".into();
    assert!(invalid.validate().is_err());
    invalid.functional_constraint = "CF".into();
    invalid.object_reference = "SampleIEDDevice1/LLN0.Mod.ctlModel".into();
    assert!(invalid.validate().is_err());
    invalid.object_reference = "SampleIEDDevice1/LLN0.Mod.ctlModel.subfield".into();
    assert!(invalid.validate().is_err());
    invalid.object_reference = "SampleIEDDevice1/LLN0.Mod.SBO.subfield".into();
    assert!(invalid.validate().is_err());

    let control: PointConfig = serde_json::from_value(serde_json::json!({
        "kind":"control",
        "configuration":{
            "objectReference":"SampleIEDDevice1/GGIO1.SPCSO2",
            "expectedControlModel":2,
            "originCategory":3,
            "originIdentifierHex":"6e672d67617465776179",
            "synchronismCheck":false,
            "interlockingCheck":false,
            "test":false,
            "sboClass":"operateOnce",
            "selectionTimeoutMs":1000
        }
    }))?;
    let PointConfig::Control(control) = control else {
        return Err(anyhow!("control was decoded as another purpose"));
    };
    control.validate()?;
    let mut retained = control.clone();
    retained.sbo_class = Some(SboClass::OperateMany);
    retained.validate()?;
    let mut invalid = control.clone();
    invalid.expected_control_model = 4;
    assert!(invalid.validate().is_err());
    invalid.expected_control_model = 2;
    invalid.object_reference = "SampleIEDDevice1/GGIO1.SPCSO2.ctlVal".into();
    assert!(invalid.validate().is_err());
    invalid.object_reference = control.object_reference.clone();
    invalid.origin_identifier_hex = "xyz".into();
    assert!(invalid.validate().is_err());
    let runtime = |config: PointConfig, access_mode| -> AnyhowResult<PointModel> {
        Ok(PointModel {
            id: 3,
            device_id: 2,
            name: "IEC point".into(),
            key: "iec-point".into(),
            r#type: DataPointType::Telemetry,
            data_type: DataType::Boolean,
            access_mode,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            driver_config: serde_json::to_value(config)?,
        })
    };
    let both = PointConfig::ReadWrite {
        read: read.clone(),
        write: parameter.clone(),
    };
    let converted =
        Iec61850Converter.convert_runtime_point(runtime(both.clone(), AccessMode::ReadWrite)?)?;
    assert_eq!(converted.access_mode(), AccessMode::ReadWrite);
    let projected = converted
        .downcast_ref::<Point>()
        .context("combined reader")?;
    assert_eq!(projected.root.item.as_ref(), "LLN0$ST$Mod");
    assert_eq!(
        projected
            .writer
            .as_ref()
            .context("combined writer")?
            .root
            .item
            .as_ref(),
        "LLN0$SP$Mod$setVal"
    );
    for mode in [AccessMode::Read, AccessMode::Write] {
        assert!(Iec61850Converter
            .convert_runtime_point(runtime(both.clone(), mode)?)
            .is_err());
    }
    let mut other = parameter.clone();
    other.object_reference = "OtherDevice/LLN0.Mod.setVal".into();
    assert!(Iec61850Converter
        .convert_runtime_point(runtime(
            PointConfig::ReadWrite {
                read: read.clone(),
                write: other
            },
            AccessMode::ReadWrite
        )?)
        .is_err());
    Iec61850Converter.convert_runtime_point(runtime(PointConfig::Read(read), AccessMode::Read)?)?;
    let writable = Iec61850Converter.convert_runtime_point(runtime(
        PointConfig::ParameterWrite(parameter.clone()),
        AccessMode::Write,
    )?)?;
    assert_eq!(writable.access_mode(), AccessMode::Write);
    let mut transformed = runtime(
        PointConfig::ParameterWrite(parameter.clone()),
        AccessMode::Write,
    )?;
    transformed.transform.transform_scale = Some(2.0);
    assert!(Iec61850Converter
        .convert_runtime_point(transformed)
        .is_err());
    let mut retyped = runtime(PointConfig::ParameterWrite(parameter), AccessMode::Write)?;
    retyped.transform.transform_data_type = Some(DataType::Float64);
    assert!(Iec61850Converter.convert_runtime_point(retyped).is_err());
    let co = Iec61850Converter.convert_runtime_point(runtime(
        PointConfig::Control(control.clone()),
        AccessMode::Write,
    )?)?;
    assert_eq!(co.access_mode(), AccessMode::Write);
    assert!(Iec61850Converter
        .convert_runtime_point(runtime(PointConfig::Control(control), AccessMode::Read)?)
        .is_err());
    Ok(())
}

#[test]
fn operator_schema_separates_read_parameter_and_control_engineering() -> AnyhowResult<()> {
    let schemas = metadata::build_metadata();
    let purpose = schemas
        .point
        .iter()
        .find_map(|node| match node {
            Node::Field(field) if field.path == "kind" => Some(field),
            _ => None,
        })
        .context("IEC point purpose field")?;
    let UiDataType::Enum { items } = &purpose.data_type else {
        return Err(anyhow!("IEC point purpose must be a finite choice"));
    };
    assert_eq!(
        items
            .iter()
            .map(|item| item.key.clone())
            .collect::<Vec<_>>(),
        vec![
            serde_json::json!("read"),
            serde_json::json!("readWrite"),
            serde_json::json!("parameterWrite"),
            serde_json::json!("control"),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            serde_json::json!("gooseRead"),
        ]
    );
    let union = schemas
        .point
        .iter()
        .find_map(|node| match node {
            Node::Union(union) if union.discriminator == "kind" => Some(union),
            _ => None,
        })
        .context("IEC point purpose conditional fields")?;
    let parameter = union
        .mapping
        .iter()
        .find(|case| case.case_value == "parameterWrite")
        .context("parameter Write schema branch")?;
    assert!(matches!(
        parameter.children.as_slice(),
        [Node::Field(field)] if field.path == "configuration.functionalConstraint"
    ));
    let control = union
        .mapping
        .iter()
        .find(|case| case.case_value == "control")
        .context("CO control schema branch")?;
    let control_paths = control
        .children
        .iter()
        .filter_map(|node| match node {
            Node::Field(field) => Some(field.path.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(control_paths.contains(&"configuration.expectedControlModel"));
    assert!(control_paths.contains(&"configuration.terminationTimeoutMs"));
    assert!(!control_paths.contains(&"configuration.functionalConstraint"));
    Ok(())
}

#[test]
fn parameter_write_uses_the_exact_online_mms_scalar_shape() -> AnyhowResult<()> {
    let limits = Limits::default();
    let mut charged = 0;
    let signed = Shape::compile(
        &TypeSpecification::Integer(13),
        (&limits).into(),
        &mut charged,
    )
    .map_err(|cause| config_error(cause.to_string()))?;
    assert_eq!(
        ScalarCodec { shape: &signed }.encode_write(&NGValue::Int16(4095))?,
        Data::Integer(4095)
    );
    assert!(ScalarCodec { shape: &signed }
        .encode_write(&NGValue::Int16(4096))
        .is_err());
    assert!(ScalarCodec { shape: &signed }
        .encode_write(&NGValue::Int8(1))
        .is_err());

    let visible = Shape::compile(
        &TypeSpecification::VisibleString(-8),
        (&limits).into(),
        &mut charged,
    )
    .map_err(|cause| config_error(cause.to_string()))?;
    assert_eq!(
        ScalarCodec { shape: &visible }.encode_write(&NGValue::String(Arc::from("READY")))?,
        Data::VisibleString(Cow::Borrowed("READY"))
    );
    assert!(ScalarCodec { shape: &visible }
        .encode_write(&NGValue::String(Arc::from("状态")))
        .is_err());
    assert!(ScalarCodec { shape: &visible }
        .encode_write(&NGValue::String(Arc::from("123456789")))
        .is_err());

    let utf8 = Shape::compile(
        &TypeSpecification::MmsString(-3),
        (&limits).into(),
        &mut charged,
    )
    .map_err(|cause| config_error(cause.to_string()))?;
    assert_eq!(
        ScalarCodec { shape: &utf8 }.encode_write(&NGValue::String(Arc::from("电")))?,
        Data::MmsString(Cow::Borrowed("电"))
    );
    assert!(ScalarCodec { shape: &utf8 }
        .encode_write(&NGValue::String(Arc::from("电流状态")))
        .is_err());

    let bits = Shape::compile(
        &TypeSpecification::BitString(13),
        (&limits).into(),
        &mut charged,
    )
    .map_err(|cause| config_error(cause.to_string()))?;
    assert!(ScalarCodec { shape: &bits }
        .encode_write(&NGValue::Binary(BinaryValue::from(&[3, 0x80, 0x00])))
        .is_ok());
    assert!(ScalarCodec { shape: &bits }
        .encode_write(&NGValue::Binary(BinaryValue::from(&[3, 0x80, 0x07])))
        .is_err());

    let time = Shape::compile(
        &TypeSpecification::BinaryTime(false),
        (&limits).into(),
        &mut charged,
    )
    .map_err(|cause| config_error(cause.to_string()))?;
    assert!(ScalarCodec { shape: &time }
        .encode_write(&NGValue::Binary(BinaryValue::from(&[
            0x05, 0x26, 0x5b, 0xff
        ])))
        .is_ok());
    assert!(ScalarCodec { shape: &time }
        .encode_write(&NGValue::Binary(BinaryValue::from(&[
            0x05, 0x26, 0x5c, 0x00
        ])))
        .is_err());

    let utc = Shape::compile(&TypeSpecification::UtcTime, (&limits).into(), &mut charged)
        .map_err(|cause| config_error(cause.to_string()))?;
    assert!(ScalarCodec { shape: &utc }
        .encode_write(&NGValue::Timestamp(1_700_000_000_000))
        .is_err());
    let raw_time = NGValue::Binary(BinaryValue::from(&[0, 0, 0, 1, 0, 0, 0, 0x20]));
    assert_eq!(
        ScalarCodec { shape: &utc }.encode_write(&raw_time)?,
        Data::UtcTime([0, 0, 0, 1, 0, 0, 0, 0x20])
    );

    let aggregate = Shape::compile(
        &TypeSpecification::Structure {
            packed: false,
            components: vec![TypeComponent {
                name: Some(Cow::Borrowed("setVal")),
                specification: TypeSpecification::Boolean,
            }],
        },
        (&limits).into(),
        &mut charged,
    )
    .map_err(|cause| config_error(cause.to_string()))?;
    assert!(ScalarCodec { shape: &aggregate }
        .check_writable_type(DataType::Boolean)
        .is_err());
    Ok(())
}
#[test]
fn remote_type_paths_and_cumulative_catalog_budget_are_enforced() -> AnyhowResult<()> {
    let spec = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some(Cow::Borrowed("samples")),
            specification: TypeSpecification::Array {
                packed: false,
                elements: 2,
                element: Box::new(TypeSpecification::Integer(128)),
            },
        }],
    };
    let shape = Shape::compile(&spec, (&Limits::default()).into(), &mut 0)
        .map_err(|cause| config_error(cause.to_string()))?;
    let path = [PathStep::Component("samples".into()), PathStep::Index(1)];
    assert!(matches!(
        shape.path(path.iter().map(Step::from))?.1,
        Shape::Signed(128)
    ));
    assert!(matches!(
        shape.path([Step::Index(0)].into_iter()),
        Err(ProtocolError::InvalidSchema { .. })
    ));
    assert!(matches!(
        shape.path([Step::Component("samples"), Step::Index(2)].into_iter()),
        Err(ProtocolError::InvalidSchema { .. })
    ));
    let good = Data::Structure(vec![Data::Array(vec![
        Data::Integer(i128::MIN),
        Data::Integer(i128::MAX),
    ])]);
    shape.validate(&good)?;
    assert!(matches!(
        shape.validate(&Data::Structure(vec![Data::Array(vec![Data::Integer(1)])])),
        Err(ProtocolError::InvalidSchema { .. })
    ));
    let limits = Limits {
        max_schema_bytes: 1,
        ..Limits::default()
    };
    assert!(matches!(
        Shape::compile(&spec, (&limits).into(), &mut 0)
            .map_err(|cause| config_error(cause.to_string())),
        Err(DriverError::ConfigurationError(_))
    ));
    Ok(())
}
#[test]
fn quality_wire_bits_timestamp_fraction_and_absent_source_fields_are_independent(
) -> AnyhowResult<()> {
    let shape = Shape::Structure(vec![
        (Some(Arc::from("q")), Shape::Bits(-13)),
        (Some(Arc::from("t")), Shape::Utc),
    ]);
    // Public reference API Quality_toMmsValue emits 84 03 03 40 00 for INVALID.
    let mut decode = DecodeBudget::new(Default::default())?;
    let invalid = data::decode(&[0x84, 3, 3, 0x40, 0], DataLimits::default(), &mut decode)?;
    let root = Data::Structure(vec![invalid, Data::UtcTime([0, 0, 0, 1, 0x80, 0, 0, 0xe7])]);
    shape.validate(&root)?;
    let explicit = point(3, DataType::Binary, true)?;
    let sample = Mapping::new(&shape, &explicit)?.sample(
        &explicit,
        &root,
        Utc::now(),
        GENERATION,
        Arc::clone(&explicit.key),
    )?;
    assert_eq!(sample.source_quality.validity, QualityValidity::Invalid);
    assert_eq!(
        sample
            .source_time
            .context("source time")?
            .timestamp_nanos_opt(),
        Some(1_500_000_000)
    );
    let quality = sample.time_quality.context("time quality")?;
    assert!(
        quality.clock_failure == Some(true)
            && quality.clock_not_synchronized == Some(true)
            && quality.leap_seconds_known == Some(true)
    );
    assert_eq!(quality.accuracy, Some(7));
    let implicit = point(4, DataType::Binary, false)?;
    let sample = Mapping::new(&shape, &implicit)?.sample(
        &implicit,
        &root,
        Utc::now(),
        GENERATION,
        Arc::clone(&implicit.key),
    )?;
    assert_eq!(sample.source_quality.validity, QualityValidity::Unknown);
    assert_eq!(sample.source_time, None);
    assert_eq!(sample.time_quality, None);
    assert_eq!(sample.value, Some(NGValue::Binary(vec![3, 0x40, 0].into())));
    let marker = mapping::stale(&implicit, GENERATION, Arc::clone(&implicit.key));
    assert_eq!(marker.update_kind, SampleUpdateKind::Freshness);
    assert_eq!(marker.freshness, Freshness::Stale);
    assert_eq!(marker.value, None);
    assert_eq!(marker.origin.session_epoch.map(SessionEpoch::get), Some(9));
    Ok(())
}

#[test]
fn report_time_of_entry_uses_the_mms_1984_epoch_and_rejects_invalid_day_time() -> AnyhowResult<()> {
    assert_eq!(
        mapping::report_time_of_entry([0, 0, 0, 0, 0, 0])?.timestamp_millis(),
        441_763_200_000
    );
    assert_eq!(
        mapping::report_time_of_entry([0, 0, 0, 0, 0, 1])?.timestamp_millis(),
        441_849_600_000
    );
    assert_eq!(
        mapping::report_time_of_entry([0x05, 0x26, 0x5b, 0xff, 0, 0])?.timestamp_millis(),
        441_849_599_999
    );
    assert!(matches!(
        mapping::report_time_of_entry([0x05, 0x26, 0x5c, 0, 0, 0]),
        Err(DriverError::ConfigurationError(_))
    ));
    Ok(())
}
#[test]
fn int128_mapping_does_not_round_through_float_or_accept_a_narrow_type() -> AnyhowResult<()> {
    let mut point =
        Arc::try_unwrap(point(3, DataType::Int128, false)?).map_err(|_| anyhow!("point shared"))?;
    point.config.value_path.clear();
    let shape = Shape::Signed(128);
    let mapping = Mapping::new(&shape, &point)?;
    for value in [i128::MIN, i128::MAX] {
        assert_eq!(
            mapping
                .sample(
                    &point,
                    &Data::Integer(value),
                    Utc::now(),
                    GENERATION,
                    Arc::clone(&point.key)
                )?
                .value,
            Some(NGValue::Int128(value))
        );
    }
    point.data_type = DataType::Int64;
    assert!(matches!(
        Mapping::new(&shape, &point),
        Err(DriverError::ConfigurationError(_))
    ));
    Ok(())
}
#[tokio::test]
async fn full_admission_quota_returns_failure_without_bypassing_host_admission() -> AnyhowResult<()>
{
    let (ctx, items, ingress) = fixture(102, vec![point(3, DataType::Binary, false)?])?;
    let channel = Arc::clone(&ctx.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    let catalog = Arc::new(MmsCatalog::new(&ctx, &channel)?);
    let handle = MmsHandle::new(
        channel,
        catalog,
        Arc::clone(&ingress) as Arc<dyn SampleIngress>,
        ctx.pending_ingress.clone(),
    );
    let (tx, mut rx) = mpsc::channel(1);
    handle.live.store(Some(Arc::new(Live {
        generation: GENERATION,
        calling_window: 1,
        send_bound: 65536,
        receive_bound: 65536,
        tx,
        control_tx: mpsc::channel(1).0,
        controls: Arc::new(BTreeMap::new()),
        control_bytes: Arc::new(Semaphore::new(1024)),
        control_count: Arc::new(Semaphore::new(1)),
        cancel: CancellationToken::new(),
        quota: Arc::new(Semaphore::new(0)),
        result_bytes: Arc::new(Semaphore::new(1024)),
    })));
    assert!(matches!(
        collect_compiled(&handle, &items, collection_context(&items)?).await,
        Err(DriverError::ServiceUnavailable)
    ));
    assert!(rx.try_recv().is_err());
    let accepted = ingress.accepted.lock().map_err(|_| anyhow!("poisoned"))?;
    assert!(
        accepted.is_empty(),
        "only the host may dispose of a failed poll"
    );
    Ok(())
}
async fn ready(
    ctx: SouthwardInitContext,
) -> AnyhowResult<(
    Arc<SupervisorLoop<MmsConnector>>,
    SupervisorHandle,
    Arc<MmsHandle>,
)> {
    let ingress = Arc::clone(&ctx.ingress);
    let connector = MmsConnector::new(ctx).await?;
    let (supervisor, mut states) =
        SupervisorLoop::new_noop(connector, SupervisorParams::default(), Some(ingress));
    let supervisor = Arc::new(supervisor);
    let task = Arc::clone(&supervisor).start();
    let waited = timeout(Duration::from_secs(8), async {
        loop {
            let state = states.borrow().clone();
            if state.phase == Phase::Connected {
                return Ok(());
            }
            if state.phase == Phase::Failed {
                return Err(anyhow!("peer startup failed: {state:?}"));
            }
            states.changed().await?;
        }
    })
    .await;
    if let Err(cause) = waited.as_ref() {
        task.stop().await?;
        return Err(anyhow!("peer Ready timeout: {cause}"));
    }
    if let Err(cause) = waited? {
        task.stop().await?;
        return Err(cause);
    }
    let handle = supervisor.load_handle().context("Ready handle")?;
    Ok((supervisor, task, handle))
}
fn peer() -> AnyhowResult<SocketAddr> {
    let address = env::var("NG_IEC61850_PEER_ADDR")?.parse::<SocketAddr>()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("test peer must be loopback"));
    }
    Ok(address)
}

fn large_read_request(name: &str) -> Request<'_> {
    Request::Read {
        specification_with_result: false,
        access: VariableAccess::Explicit(
            (0..250)
                .map(|_| ObjectName::Domain {
                    domain: Cow::Borrowed("SampleIEDDevice1"),
                    item: Cow::Borrowed(name),
                })
                .map(Into::into)
                .collect(),
        ),
    }
}

#[tokio::test]
#[ignore = "requires the fixed-commit external MMS peer via cargo xtask verify fixtures --suite iec61850"]
async fn reference_peer_negotiated_window_holds_two_real_requests() -> AnyhowResult<()> {
    let target = peer()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let reverse_next_pair = Arc::new(AtomicBool::new(false));
    let reverse = Arc::clone(&reverse_next_pair);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(target).await?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let upstream = async {
            io::copy(&mut client_reader, &mut server_writer).await?;
            Ok::<(), AnyhowError>(())
        };
        let downstream = async {
            loop {
                let first = read_tpkt(&mut server_reader).await?;
                if reverse.swap(false, Ordering::SeqCst) {
                    let second =
                        timeout(Duration::from_secs(2), read_tpkt(&mut server_reader)).await??;
                    client_writer.write_all(&second).await?;
                    client_writer.write_all(&first).await?;
                    return Ok::<(), AnyhowError>(());
                }
                client_writer.write_all(&first).await?;
            }
        };
        tokio::select! {
            result = upstream => result,
            result = downstream => result,
        }
    });
    let mut config = configuration(port)?;
    config.limits.max_outstanding_requests = 2;
    let stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let mut link = Link::new(
        MeteredStream::new(stream, Arc::new(NoopSouthwardTransportMeter)),
        &config,
        1,
        5000,
    )?;
    let cancel = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    link.establish(
        &config,
        Purpose::Acquisition(CollectionType::Collection),
        deadline,
        &cancel,
    )
    .await?;
    assert_eq!(link.calling_window()?, 2);
    reverse_next_pair.store(true, Ordering::SeqCst);
    let attributes = Request::GetVariableAccessAttributes(ObjectName::Domain {
        domain: Cow::Borrowed("SampleIEDDevice1"),
        item: Cow::Borrowed("LLN0$ST$Mod"),
    });
    let read = Request::Read {
        specification_with_result: false,
        access: VariableAccess::Explicit(
            vec![ObjectName::Domain {
                domain: Cow::Borrowed("SampleIEDDevice1"),
                item: Cow::Borrowed("LLN0$ST$Mod"),
            }]
            .into_iter()
            .map(Into::into)
            .collect(),
        ),
    };
    let attributes_ticket = link.submit(&attributes, deadline, &cancel).await?;
    let read_ticket = link.submit(&read, deadline, &cancel).await?;
    assert_eq!(link.outstanding_count()?, 2);
    assert!(link.submit(&read, deadline, &cancel).await.is_err());
    assert!(!link.poisoned());
    for expected in [read_ticket, attributes_ticket] {
        let mut payload = timeout(Duration::from_secs(3), link.receive_payload()).await??;
        let (_, outcome) = link.classify(&mut payload)?;
        match outcome {
            ReceiveOutcome::Matched {
                ticket,
                pdu:
                    Pdu::Response {
                        service: Response::GetVariableAccessAttributes { .. },
                        ..
                    },
            } if ticket == attributes_ticket && ticket == expected => {}
            ReceiveOutcome::Matched {
                ticket,
                pdu:
                    Pdu::Response {
                        service: Response::Read { .. },
                        ..
                    },
            } if ticket == read_ticket && ticket == expected => {}
            result => return Err(anyhow!("unexpected overlapped MMS result: {result:?}")),
        }
    }
    assert_eq!(link.outstanding_count()?, 0);
    drop(link);
    timeout(Duration::from_secs(2), proxy).await???;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the fixed-commit external MMS peer via cargo xtask verify fixtures --suite iec61850"]
async fn reference_peer_cancelled_partial_send_cannot_reuse_its_association() -> AnyhowResult<()> {
    let target = peer()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let stop_after_first_segment = Arc::new(AtomicBool::new(false));
    let segment_seen = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let proxy_stop = Arc::clone(&stop_after_first_segment);
    let proxy_seen = Arc::clone(&segment_seen);
    let proxy_release = Arc::clone(&release);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(target).await?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let downstream =
            tokio::spawn(async move { io::copy(&mut server_reader, &mut client_writer).await });
        loop {
            let frame = read_tpkt(&mut client_reader).await?;
            server_writer.write_all(&frame).await?;
            if proxy_stop.swap(false, Ordering::SeqCst) {
                proxy_seen.notify_one();
                proxy_release.notified().await;
                break;
            }
        }
        let mut discarded = 0usize;
        let mut bytes = [0u8; 8192];
        loop {
            let count = timeout(Duration::from_secs(2), client_reader.read(&mut bytes)).await??;
            if count == 0 {
                break;
            }
            discarded = discarded
                .checked_add(count)
                .ok_or_else(|| anyhow!("partial-send drain count overflow"))?;
            if discarded > Limits::default().max_pdu_bytes {
                return Err(anyhow!("partial-send drain exceeded one MMS request"));
            }
        }
        drop(server_writer);
        downstream.abort();
        let _ = downstream.await;
        Ok::<(), AnyhowError>(())
    });
    let mut config = configuration(port)?;
    config.limits.max_read_variables = 256;
    let stream = TcpStream::connect(("127.0.0.1", port)).await?;
    SockRef::from(&stream).set_send_buffer_size(1024)?;
    let mut link = Link::new(
        MeteredStream::new(stream, Arc::new(NoopSouthwardTransportMeter)),
        &config,
        1,
        5000,
    )?;
    let cancel = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    link.establish(
        &config,
        Purpose::Acquisition(CollectionType::Collection),
        deadline,
        &cancel,
    )
    .await?;
    stop_after_first_segment.store(true, Ordering::SeqCst);
    let long_item = "X".repeat(180);
    let request = large_read_request(&long_item);
    let mut send = Box::pin(link.submit(&request, deadline, &cancel));
    tokio::select! {
        result = &mut send => return Err(anyhow!("large MMS request completed before fault injection: {result:?}")),
        result = timeout(Duration::from_secs(2), segment_seen.notified()) => result?,
    }
    if let Ok(result) = timeout(Duration::from_millis(50), &mut send).await {
        return Err(anyhow!(
            "MMS request did not remain partially sent: {result:?}"
        ));
    }
    cancel.cancel();
    assert!(matches!(
        timeout(Duration::from_secs(2), &mut send).await?,
        Err(DriverError::ServiceUnavailable)
    ));
    drop(send);
    assert!(link.poisoned());
    assert!(link.submit(&request, deadline, &cancel).await.is_err());
    drop(link);
    release.notify_one();
    timeout(Duration::from_secs(2), proxy).await???;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the fixed-commit external MMS peer via cargo xtask verify fixtures --suite iec61850"]
async fn reference_peer_reader_observes_close_while_writer_is_backpressured() -> AnyhowResult<()> {
    let target = peer()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let stop_after_first_segment = Arc::new(AtomicBool::new(false));
    let segment_seen = Arc::new(Notify::new());
    let close_reader = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let proxy_stop = Arc::clone(&stop_after_first_segment);
    let proxy_seen = Arc::clone(&segment_seen);
    let proxy_close = Arc::clone(&close_reader);
    let proxy_release = Arc::clone(&release);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(target).await?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let downstream = tokio::spawn(async move {
            tokio::select! {
                result = io::copy(&mut server_reader, &mut client_writer) => {
                    result?;
                }
                _ = proxy_close.notified() => {}
            }
            client_writer.shutdown().await
        });
        loop {
            let frame = read_tpkt(&mut client_reader).await?;
            server_writer.write_all(&frame).await?;
            if proxy_stop.swap(false, Ordering::SeqCst) {
                proxy_seen.notify_one();
                close_reader.notify_one();
                proxy_release.notified().await;
                break;
            }
        }
        drop(server_writer);
        downstream.await??;
        Ok::<(), AnyhowError>(())
    });
    let mut config = configuration(port)?;
    config.limits.max_read_variables = 256;
    let stream = TcpStream::connect(("127.0.0.1", port)).await?;
    SockRef::from(&stream).set_send_buffer_size(1024)?;
    let mut link = Link::new(
        MeteredStream::new(stream, Arc::new(NoopSouthwardTransportMeter)),
        &config,
        1,
        5000,
    )?;
    let cancel = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    link.establish(
        &config,
        Purpose::Acquisition(CollectionType::Collection),
        deadline,
        &cancel,
    )
    .await?;
    let mut writer = link.activate()?;
    stop_after_first_segment.store(true, Ordering::SeqCst);
    let long_item = "X".repeat(180);
    let request = large_read_request(&long_item);
    let mut pending = link.prepare_request(
        &request,
        RequestDeadlines {
            send: deadline,
            response: deadline,
        },
    )?;
    let mut writing = Box::pin(async {
        loop {
            match writer.advance(&mut pending).await? {
                WriteStep::More => {}
                WriteStep::Complete(ticket) => return Ok::<_, DriverError>(ticket),
            }
        }
    });
    timeout(Duration::from_secs(2), async {
        tokio::select! {
            result = &mut writing => Err(anyhow!("writer completed before backpressure: {result:?}")),
            _ = segment_seen.notified() => Ok(()),
        }
    })
    .await??;
    let read = timeout(Duration::from_secs(2), async {
        tokio::select! {
            result = &mut writing => Err(anyhow!("writer completed before the close was read: {result:?}")),
            received = link.receive_payload() => Ok(received),
        }
    })
    .await??;
    assert!(matches!(read, Err(DriverError::SessionError(_))));
    drop(writing);
    link.invalidate();
    drop(writer);
    drop(link);
    release.notify_one();
    timeout(Duration::from_secs(2), proxy).await???;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the fixed-commit external MMS peer via cargo xtask verify fixtures --suite iec61850"]
async fn reference_peer_two_poll_jobs_overlap_and_survive_reordered_responses() -> AnyhowResult<()>
{
    let target = peer()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let reverse_next_pair = Arc::new(AtomicBool::new(false));
    let reverse = Arc::clone(&reverse_next_pair);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(target).await?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let upstream = tokio::spawn(async move {
            match io::copy(&mut client_reader, &mut server_writer).await {
                Ok(_) => Ok::<(), IoError>(()),
                Err(cause) if cause.kind() == StdErrorKind::ConnectionReset => Ok(()),
                Err(cause) => Err(cause),
            }
        });
        let mut reversed = false;
        loop {
            let first = match read_tpkt(&mut server_reader).await {
                Ok(frame) => frame,
                Err(cause)
                    if reversed
                        && cause.downcast_ref::<IoError>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
                            )
                        }) =>
                {
                    break;
                }
                Err(cause) => return Err(cause),
            };
            if reverse.swap(false, Ordering::SeqCst) {
                let second =
                    timeout(Duration::from_secs(2), read_tpkt(&mut server_reader)).await??;
                client_writer.write_all(&second).await?;
                client_writer.write_all(&first).await?;
                reversed = true;
            } else {
                client_writer.write_all(&first).await?;
            }
        }
        upstream.await??;
        Ok::<bool, AnyhowError>(reversed)
    });
    let (ctx, items, _) = fixture(port, vec![point(3, DataType::Binary, false)?])?;
    let (_, task, handle) = ready(ctx).await?;
    let first_context = collection_context(&items)?;
    let second_context = CollectionContext::new(
        CollectionIdentity {
            generation: GENERATION,
            attempt: 2,
        },
        CollectionPlan::from_items(&items, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?,
        Instant::now() + Duration::from_secs(3),
        CancellationToken::new(),
    )?;
    reverse_next_pair.store(true, Ordering::SeqCst);
    let (first, second) = tokio::join!(
        collect_compiled(&handle, &items, first_context),
        collect_compiled(&handle, &items, second_context),
    );
    task.stop().await?;
    for result in [first?, second?] {
        let data = result.data();
        let [batch] = data else {
            return Err(anyhow!("overlapped poll returned the wrong batch count"));
        };
        let [sample] = samples(batch) else {
            return Err(anyhow!("overlapped poll returned the wrong sample count"));
        };
        assert_eq!(sample.update_kind, SampleUpdateKind::Observation);
    }
    assert!(timeout(Duration::from_secs(2), proxy).await???);
    Ok(())
}

#[tokio::test]
#[ignore = "requires the fixed-commit external MMS peer via cargo xtask verify fixtures --suite iec61850"]
async fn reference_peer_one_poll_keeps_all_chunks_under_a_single_host_attempt() -> AnyhowResult<()>
{
    let mut second =
        Arc::try_unwrap(point(4, DataType::Binary, false)?).map_err(|_| anyhow!("point shared"))?;
    second.config.object_reference = "SampleIEDDevice1/LLN0.Beh".into();
    second.root = second.config.validate()?;
    second.source_id = second.config.source_id(&second.root)?;
    let (mut ctx, items, _) = fixture(
        peer()?.port(),
        vec![point(3, DataType::Binary, false)?, Arc::new(second)],
    )?;
    let channel = Arc::clone(&ctx.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    let mut config = channel.config.clone();
    config.limits.max_read_variables = 1;
    ctx.runtime_channel = Arc::new(MmsChannel {
        id: channel.id,
        name: channel.name.clone(),
        driver_id: channel.driver_id,
        collection_type: channel.collection_type,
        report_type: channel.report_type,
        period: channel.period,
        status: channel.status,
        connection_policy: channel.connection_policy.clone(),
        config,
    });
    let (_, task, handle) = ready(ctx).await?;
    let result = collect_compiled(&handle, &items, collection_context(&items)?).await;
    task.stop().await?;
    let outcome = result?;
    let [batch] = outcome.data() else {
        return Err(anyhow!("chunked poll returned the wrong batch count"));
    };
    let values = samples(batch);
    assert_eq!(values.len(), 2);
    assert!(values
        .iter()
        .all(|sample| sample.update_kind == SampleUpdateKind::Observation));
    Ok(())
}

#[tokio::test]
#[ignore = "requires the fixed-commit external MMS peer via cargo xtask verify fixtures --suite iec61850"]
async fn reference_peer_cancelled_poll_does_not_complete_or_block_another_ticket(
) -> AnyhowResult<()> {
    let target = peer()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let withhold = Arc::new(AtomicBool::new(false));
    let held = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let proxy_withhold = Arc::clone(&withhold);
    let proxy_held = Arc::clone(&held);
    let proxy_release = Arc::clone(&release);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(target).await?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let upstream = tokio::spawn(async move {
            match io::copy(&mut client_reader, &mut server_writer).await {
                Ok(_) => Ok::<(), IoError>(()),
                Err(cause) if cause.kind() == StdErrorKind::ConnectionReset => Ok(()),
                Err(cause) => Err(cause),
            }
        });
        let mut paired = false;
        loop {
            let first = match read_tpkt(&mut server_reader).await {
                Ok(frame) => frame,
                Err(cause)
                    if paired
                        && cause.downcast_ref::<IoError>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
                            )
                        }) =>
                {
                    break;
                }
                Err(cause) => return Err(cause),
            };
            if proxy_withhold.swap(false, Ordering::SeqCst) {
                let second =
                    timeout(Duration::from_secs(2), read_tpkt(&mut server_reader)).await??;
                paired = true;
                proxy_held.notify_one();
                proxy_release.notified().await;
                client_writer.write_all(&second).await?;
                client_writer.write_all(&first).await?;
            } else {
                client_writer.write_all(&first).await?;
            }
        }
        upstream.await??;
        Ok::<bool, AnyhowError>(paired)
    });
    let (ctx, items, _) = fixture(port, vec![point(3, DataType::Binary, false)?])?;
    let (_, task, handle) = ready(ctx).await?;
    let first_cancel = CancellationToken::new();
    let first_context = CollectionContext::new(
        CollectionIdentity {
            generation: GENERATION,
            attempt: 1,
        },
        CollectionPlan::from_items(&items, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?,
        Instant::now() + Duration::from_secs(3),
        first_cancel.clone(),
    )?;
    let second_context = CollectionContext::new(
        CollectionIdentity {
            generation: GENERATION,
            attempt: 2,
        },
        CollectionPlan::from_items(&items, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?,
        Instant::now() + Duration::from_secs(3),
        CancellationToken::new(),
    )?;
    withhold.store(true, Ordering::SeqCst);
    let first_items = items.clone();
    let second_items = items.clone();
    let first_handle = Arc::clone(&handle);
    let second_handle = Arc::clone(&handle);
    let first =
        tokio::spawn(
            async move { collect_compiled(&first_handle, &first_items, first_context).await },
        );
    let second = tokio::spawn(async move {
        collect_compiled(&second_handle, &second_items, second_context).await
    });
    timeout(Duration::from_secs(2), held.notified()).await?;
    first_cancel.cancel();
    assert!(matches!(
        timeout(Duration::from_secs(2), first).await??,
        Err(DriverError::ServiceUnavailable)
    ));
    release.notify_one();
    let second = timeout(Duration::from_secs(2), second).await???;
    let [batch] = second.data() else {
        return Err(anyhow!("surviving poll returned the wrong batch count"));
    };
    assert_eq!(samples(batch)[0].update_kind, SampleUpdateKind::Observation);
    task.stop().await?;
    assert!(timeout(Duration::from_secs(2), proxy).await???);
    Ok(())
}

#[tokio::test]
#[ignore = "requires the fixed-commit external MMS peer via cargo xtask verify fixtures --suite iec61850"]
async fn reference_peer_window_one_expires_queued_poll_without_transmitting_it() -> AnyhowResult<()>
{
    let target = peer()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let observe = Arc::new(AtomicBool::new(false));
    let hold = Arc::new(AtomicBool::new(false));
    let requests = Arc::new(AtomicUsize::new(0));
    let held = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let proxy_observe = Arc::clone(&observe);
    let proxy_hold = Arc::clone(&hold);
    let proxy_requests = Arc::clone(&requests);
    let proxy_held = Arc::clone(&held);
    let proxy_release = Arc::clone(&release);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(target).await?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let upstream = tokio::spawn(async move {
            loop {
                let frame = match read_tpkt(&mut client_reader).await {
                    Ok(frame) => frame,
                    Err(cause)
                        if cause.downcast_ref::<IoError>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
                            )
                        }) =>
                    {
                        break;
                    }
                    Err(cause) => return Err(cause),
                };
                if proxy_observe.load(Ordering::SeqCst) {
                    proxy_requests.fetch_add(1, Ordering::SeqCst);
                }
                server_writer.write_all(&frame).await?;
            }
            Ok::<(), AnyhowError>(())
        });
        loop {
            let frame = match read_tpkt(&mut server_reader).await {
                Ok(frame) => frame,
                Err(cause)
                    if cause.downcast_ref::<IoError>().is_some_and(|error| {
                        matches!(
                            error.kind(),
                            StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
                        )
                    }) =>
                {
                    break;
                }
                Err(cause) => return Err(cause),
            };
            if proxy_hold.swap(false, Ordering::SeqCst) {
                proxy_held.notify_one();
                proxy_release.notified().await;
            }
            client_writer.write_all(&frame).await?;
        }
        upstream.await??;
        Ok::<(), AnyhowError>(())
    });
    let (mut ctx, items, _) = fixture(port, vec![point(3, DataType::Binary, false)?])?;
    let channel = Arc::clone(&ctx.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    let mut config = channel.config.clone();
    config.limits.max_outstanding_requests = 1;
    ctx.runtime_channel = Arc::new(MmsChannel {
        id: channel.id,
        name: channel.name.clone(),
        driver_id: channel.driver_id,
        collection_type: channel.collection_type,
        report_type: channel.report_type,
        period: channel.period,
        status: channel.status,
        connection_policy: channel.connection_policy.clone(),
        config,
    });
    let (_, task, handle) = ready(ctx).await?;
    assert_eq!(handle.collector_concurrency_profile().get(), 1);
    observe.store(true, Ordering::SeqCst);
    hold.store(true, Ordering::SeqCst);
    let first_items = items.clone();
    let first_handle = Arc::clone(&handle);
    let first_context = collection_context(&items)?;
    let first =
        tokio::spawn(
            async move { collect_compiled(&first_handle, &first_items, first_context).await },
        );
    timeout(Duration::from_secs(2), held.notified()).await?;
    let short = CollectionContext::new(
        CollectionIdentity {
            generation: GENERATION,
            attempt: 2,
        },
        CollectionPlan::from_items(&items, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?,
        Instant::now() + Duration::from_millis(150),
        CancellationToken::new(),
    )?;
    assert!(matches!(
        collect_compiled(&handle, &items, short).await,
        Err(DriverError::Timeout(_))
    ));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    release.notify_one();
    let first = timeout(Duration::from_secs(2), first).await???;
    let [batch] = first.data() else {
        return Err(anyhow!("first poll did not complete after window release"));
    };
    assert_eq!(samples(batch).len(), 1);
    task.stop().await?;
    timeout(Duration::from_secs(2), proxy).await???;
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    Ok(())
}

async fn poll_independent_edition(port: u16) -> AnyhowResult<()> {
    let (ctx, items, ingress) = fixture(port, vec![point(3, DataType::Binary, true)?])?;
    let (supervisor, task, handle) = ready(ctx).await?;
    let result = collect_compiled(&handle, &items, collection_context(&items)?).await;
    task.stop().await?;
    let outcome = result?;
    let data = outcome.data();
    let [batch] = data else {
        return Err(anyhow!(
            "mixed-edition peer did not return exactly one batch"
        ));
    };
    let [sample] = samples(batch) else {
        return Err(anyhow!(
            "mixed-edition peer did not return exactly one sample"
        ));
    };
    assert_eq!(sample.source_quality.validity, QualityValidity::Good);
    assert_eq!(sample.origin.session_epoch, Some(GENERATION.session_epoch));
    assert!(supervisor.load_handle().is_none());
    assert!(handle.live.load().is_none());
    assert!(ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("poisoned"))?
        .is_empty());
    Ok(())
}

#[test]
fn report_projection_compiles_fcd_and_split_fcda_fields_without_inference() -> AnyhowResult<()> {
    let mut point = Arc::try_unwrap(point(3, DataType::Boolean, false)?)
        .map_err(|_| anyhow!("point shared"))?;
    point.config.value_path = vec![PathStep::Component("stVal".into())];
    point.config.quality_path = Some(vec![PathStep::Component("q".into())]);
    point.config.time_path = Some(vec![PathStep::Component("t".into())]);
    point.root = point.config.validate()?;
    point.source_id = point.config.source_id(&point.root)?;
    let (ctx, _, _) = fixture(102, vec![Arc::new(point)])?;
    let base = Arc::clone(&ctx.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    let reference = |item: &str| MmsReference {
        domain: "SampleIEDDevice1".into(),
        item: item.into(),
    };
    let source = |members: Vec<&str>, point: ReportPoint| ReportSource {
        rcb: reference("LLN0$BR$Engineered"),
        kind: ReportKind::Buffered,
        report_id: "LLN0$RP$Engineered".into(),
        data_set: reference("LLN0$dataset1"),
        conf_rev: 1,
        reservation: ReservationPolicy::BrTimed { seconds: 60 },
        members: members
            .into_iter()
            .map(reference)
            .map(|variable| ReportMember {
                variable,
                selection: Vec::new(),
            })
            .collect(),
        points: vec![point],
    };
    let catalog = |report_source: ReportSource| -> AnyhowResult<MmsCatalog> {
        let mut config = base.config.clone();
        config.report_sources = vec![report_source];
        config.validate(CollectionType::Report)?;
        let channel = MmsChannel {
            id: base.id,
            name: base.name.clone(),
            driver_id: base.driver_id,
            collection_type: CollectionType::Report,
            report_type: base.report_type,
            period: None,
            status: base.status,
            connection_policy: base.connection_policy.clone(),
            config,
        };
        Ok(MmsCatalog::new(&ctx, &channel)?)
    };
    let all_fields = ReportPoint {
        point_id: 3,
        value_member: 0,
        quality_member: Some(0),
        time_member: Some(0),
    };
    let fcd = catalog(source(vec!["LLN0$ST$Mod"], all_fields))?;
    let binding = &fcd.reports[0].points[0];
    assert_eq!(binding.value.path, [PathStep::Component("stVal".into())]);
    assert_eq!(
        binding.quality.as_ref().context("quality")?.path,
        [PathStep::Component("q".into())]
    );
    assert_eq!(
        binding.time.as_ref().context("time")?.path,
        [PathStep::Component("t".into())]
    );
    let split = ReportPoint {
        point_id: 3,
        value_member: 0,
        quality_member: Some(1),
        time_member: Some(2),
    };
    let members = vec!["LLN0$ST$Mod$stVal", "LLN0$ST$Mod$q", "LLN0$ST$Mod$t"];
    let fcda = catalog(source(members.clone(), split))?;
    let binding = &fcda.reports[0].points[0];
    assert!(binding.value.path.is_empty());
    assert!(binding.quality.as_ref().context("quality")?.path.is_empty());
    assert!(binding.time.as_ref().context("time")?.path.is_empty());
    let projection = ReportProjection::compile(
        vec![Shape::Boolean, Shape::Bits(-13), Shape::Utc]
            .into_iter()
            .map(|shape| MemberType::new(Arc::new(shape), &[], &base.config.limits, &mut 0))
            .collect::<DriverResult<Vec<_>>>()?,
        &fcda.reports[0],
        &fcda,
        &mut 0,
        &base.config.limits,
        ctx.pending_ingress.clone(),
    )?;
    let mut staged = StagedFields::new(&projection)?;
    let raw = captured_report_vector("information_report_urcb_ed2")?;
    let frame = UnconfirmedFrame::decode(&raw, MmsLimits::default(), &mut association::budget()?)?;
    let mut change = report::decode(frame.into_report(), 3, ReportLimits::default())?;
    change.members.truncate(1);
    change.members[0].value = AccessResult::Success(Data::Boolean(false));
    projection.stage(
        &[change],
        &[Decision {
            member_index: 0,
            disposition: Disposition::Use,
        }],
        Utc::now(),
        &mut staged,
        &fcda,
    )?;
    let frame = UnconfirmedFrame::decode(&raw, MmsLimits::default(), &mut association::budget()?)?;
    let mut gi = report::decode(frame.into_report(), 3, ReportLimits::default())?;
    gi.members[0].value = AccessResult::Success(Data::Boolean(true));
    gi.members[2].value = AccessResult::Success(Data::UtcTime([0, 0, 0, 1, 0, 0, 0, 0x80]));
    projection.stage(
        &[gi],
        &[
            Decision {
                member_index: 0,
                disposition: Disposition::Older,
            },
            Decision {
                member_index: 1,
                disposition: Disposition::Use,
            },
            Decision {
                member_index: 2,
                disposition: Disposition::Use,
            },
        ],
        Utc::now(),
        &mut staged,
        &fcda,
    )?;
    let projected = projection.baseline(staged, &fcda, GENERATION, 5)?;
    let [NorthwardData::Telemetry(data)] = projected.data() else {
        return Err(anyhow!("GI baseline did not preserve telemetry grouping"));
    };
    let [sample] = data.values.as_slice() else {
        return Err(anyhow!("GI baseline did not preserve complete point count"));
    };
    assert_eq!(sample.value, Some(NGValue::Boolean(false)));
    assert_eq!(
        sample
            .source_quality
            .raw
            .as_ref()
            .context("quality bits")?
            .bit_len,
        13
    );
    assert_eq!(sample.source_time.context("source time")?.timestamp(), 1);
    assert_eq!(sample.origin.source_epoch, Some(5));
    assert!(sample.protocol_time.is_some());
    let mut scratch = StagedFields::new(&projection)?;
    let frame = UnconfirmedFrame::decode(&raw, MmsLimits::default(), &mut association::budget()?)?;
    let mut quality_report = report::decode(frame.into_report(), 3, ReportLimits::default())?;
    quality_report.members.retain(|member| member.index == 1);
    projection.stage(
        &[quality_report],
        &[Decision {
            member_index: 1,
            disposition: Disposition::Use,
        }],
        Utc::now(),
        &mut scratch,
        &fcda,
    )?;
    let patches = projection.take_patches(&mut scratch, &fcda, GENERATION, 5)?;
    let [quality_patch] = patches.data() else {
        return Err(anyhow!("quality report did not produce one patch"));
    };
    assert_eq!(quality_patch.point_id, 3);
    assert!(quality_patch.value.is_none());
    assert!(quality_patch.source_quality.is_some());
    assert!(quality_patch.source_time.is_none());
    drop(patches);
    assert!(projection
        .take_patches(&mut scratch, &fcda, GENERATION, 5)?
        .data()
        .is_empty());
    let frame = UnconfirmedFrame::decode(&raw, MmsLimits::default(), &mut association::budget()?)?;
    let mut time_report = report::decode(frame.into_report(), 3, ReportLimits::default())?;
    time_report.members.retain(|member| member.index == 2);
    time_report.members[0].value =
        AccessResult::Success(Data::UtcTime([0, 0, 0, 2, 0, 0, 0, 0x80]));
    projection.stage(
        &[time_report],
        &[Decision {
            member_index: 2,
            disposition: Disposition::Use,
        }],
        Utc::now(),
        &mut scratch,
        &fcda,
    )?;
    let time_patches = projection.take_patches(&mut scratch, &fcda, GENERATION, 5)?;
    let [time_patch] = time_patches.data() else {
        return Err(anyhow!("source-time report did not produce one patch"));
    };
    assert!(time_patch.value.is_none());
    assert!(time_patch.source_quality.is_none());
    let SourceTimeUpdate::Provided(source_time) = time_patch
        .source_time
        .as_ref()
        .context("patch source time")?
    else {
        return Err(anyhow!(
            "source-time report did not carry a supplied timestamp"
        ));
    };
    assert_eq!(source_time.time.timestamp(), 2);
    assert_eq!(time_patch.origin.source_epoch, Some(5));
    let wrong = ReportPoint {
        point_id: 3,
        value_member: 1,
        quality_member: Some(0),
        time_member: Some(2),
    };
    assert!(catalog(source(members.clone(), wrong)).is_err());
    let missing_time = ReportPoint {
        point_id: 3,
        value_member: 0,
        quality_member: Some(1),
        time_member: None,
    };
    assert!(catalog(source(members, missing_time)).is_err());
    Ok(())
}

fn report_context(
    port: u16,
    kind: ReportKind,
    reservation: ReservationPolicy,
) -> AnyhowResult<(SouthwardInitContext, Arc<Ingress>)> {
    let (mut ctx, _, ingress) = fixture(port, vec![point(3, DataType::Binary, false)?])?;
    let previous = Arc::clone(&ctx.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    let mut config = previous.config.clone();
    config.limits.max_read_variables = 1;
    let domain = "SampleIEDDevice1";
    let reference = |item: &str| MmsReference {
        domain: domain.into(),
        item: item.into(),
    };
    config.report_sources = vec![ReportSource {
        rcb: reference(match kind {
            ReportKind::Buffered => "LLN0$BR$LLN0_Events_BuffRep01",
            ReportKind::Unbuffered => "LLN0$RP$unbufEV1",
        }),
        kind,
        report_id: match kind {
            ReportKind::Buffered => "LLN0$RP$brcbEV1",
            ReportKind::Unbuffered => "LLN0$RP$urcbEV1",
        }
        .into(),
        data_set: reference("LLN0$dataset1"),
        conf_rev: 1,
        reservation,
        members: ["LLN0$ST$Mod$q", "MMXU1$ST$Mod$q", "MMXU1$CF$Mod$ctlModel"]
            .into_iter()
            .map(reference)
            .map(|variable| ReportMember {
                variable,
                selection: Vec::new(),
            })
            .collect(),
        points: vec![ReportPoint {
            point_id: 3,
            value_member: 0,
            quality_member: None,
            time_member: None,
        }],
    }];
    let channel = Arc::new(MmsChannel {
        id: previous.id,
        name: previous.name.clone(),
        driver_id: previous.driver_id,
        collection_type: CollectionType::Report,
        report_type: previous.report_type,
        period: None,
        status: previous.status,
        connection_policy: previous.connection_policy.clone(),
        config,
    });
    ctx.runtime_channel = Arc::clone(&channel) as Arc<dyn RuntimeChannel>;
    Ok((ctx, ingress))
}

fn report_handle(
    port: u16,
    kind: ReportKind,
    reservation: ReservationPolicy,
) -> AnyhowResult<(MmsHandle, Arc<Ingress>)> {
    let (ctx, ingress) = report_context(port, kind, reservation)?;
    let channel = Arc::clone(&ctx.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("report channel"))?;
    let catalog = Arc::new(MmsCatalog::new(&ctx, &channel)?);
    let handle = MmsHandle::new(
        channel,
        catalog,
        Arc::clone(&ingress) as Arc<dyn SampleIngress>,
        ctx.pending_ingress.clone(),
    );
    Ok((handle, ingress))
}

fn segmented_report_handle(
    port: u16,
    kind: ReportKind,
    reservation: ReservationPolicy,
    segment_timeout_ms: u64,
) -> AnyhowResult<(MmsHandle, Arc<Ingress>)> {
    let (mut context, _, ingress) = fixture(port, vec![point(3, DataType::Binary, false)?])?;
    let previous = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    let mut config = previous.config.clone();
    config.limits.max_pdu_bytes = 1024;
    config.limits.report_segment_timeout_ms = segment_timeout_ms;
    let reference = |item: &str| MmsReference {
        domain: "SampleIEDDevice1".into(),
        item: item.into(),
    };
    let members = [
        "LLN0$ST$Mod$q",
        "LLN0$ST$SegBlob$b0",
        "LLN0$ST$SegBlob$b1",
        "LLN0$ST$SegBlob$b2",
        "LLN0$ST$SegBlob$b3",
        "LLN0$ST$SegBlob$b4",
        "LLN0$ST$SegBlob$b5",
        "LLN0$ST$SegBlob$b6",
        "LLN0$ST$SegBlob$b7",
        "LLN0$ST$SegBlob$b8",
    ];
    config.report_sources = vec![ReportSource {
        rcb: reference(match kind {
            ReportKind::Buffered => "LLN0$BR$segBRCB",
            ReportKind::Unbuffered => "LLN0$RP$segURCB",
        }),
        kind,
        report_id: match kind {
            ReportKind::Buffered => "LLN0$RP$segBRCB",
            ReportKind::Unbuffered => "LLN0$RP$segURCB",
        }
        .into(),
        data_set: reference("LLN0$segmented"),
        conf_rev: 1,
        reservation,
        members: members
            .into_iter()
            .map(reference)
            .map(|variable| ReportMember {
                variable,
                selection: Vec::new(),
            })
            .collect(),
        points: vec![ReportPoint {
            point_id: 3,
            value_member: 0,
            quality_member: None,
            time_member: None,
        }],
    }];
    let channel = Arc::new(MmsChannel {
        id: previous.id,
        name: previous.name.clone(),
        driver_id: previous.driver_id,
        collection_type: CollectionType::Report,
        report_type: previous.report_type,
        period: None,
        status: previous.status,
        connection_policy: previous.connection_policy.clone(),
        config,
    });
    context.runtime_channel = Arc::clone(&channel) as Arc<dyn RuntimeChannel>;
    let catalog = Arc::new(MmsCatalog::new(&context, &channel)?);
    Ok((
        MmsHandle::new(
            channel,
            catalog,
            Arc::clone(&ingress) as Arc<dyn SampleIngress>,
            context.pending_ingress.clone(),
        ),
        ingress,
    ))
}

fn two_source_report_context(
    port: u16,
    buffered_policy: ReservationPolicy,
) -> AnyhowResult<(SouthwardInitContext, Arc<Ingress>)> {
    let mut second = Arc::try_unwrap(point(4, DataType::Binary, false)?)
        .map_err(|_| anyhow!("second report point is shared"))?;
    second.config.object_reference = "SampleIEDDevice1/MMXU1.Mod".into();
    second.root = second.config.validate()?;
    second.source_id = second.config.source_id(&second.root)?;
    let (mut ctx, _, ingress) = fixture(
        port,
        vec![point(3, DataType::Binary, false)?, Arc::new(second)],
    )?;
    let previous = Arc::clone(&ctx.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    let mut config = previous.config.clone();
    let domain = "SampleIEDDevice1";
    let reference = |item: &str| MmsReference {
        domain: domain.into(),
        item: item.into(),
    };
    let source = |kind: ReportKind, point_id: i32, value_member: usize| ReportSource {
        rcb: reference(match kind {
            ReportKind::Buffered => "LLN0$BR$LLN0_Events_BuffRep01",
            ReportKind::Unbuffered => "LLN0$RP$unbufEV1",
        }),
        kind,
        report_id: match kind {
            ReportKind::Buffered => "LLN0$RP$brcbEV1",
            ReportKind::Unbuffered => "LLN0$RP$urcbEV1",
        }
        .into(),
        data_set: reference("LLN0$dataset1"),
        conf_rev: 1,
        reservation: match kind {
            ReportKind::Buffered => buffered_policy,
            ReportKind::Unbuffered => ReservationPolicy::UrUnreserved,
        },
        members: ["LLN0$ST$Mod$q", "MMXU1$ST$Mod$q", "MMXU1$CF$Mod$ctlModel"]
            .into_iter()
            .map(reference)
            .map(|variable| ReportMember {
                variable,
                selection: Vec::new(),
            })
            .collect(),
        points: vec![ReportPoint {
            point_id,
            value_member,
            quality_member: None,
            time_member: None,
        }],
    };
    config.report_sources = vec![
        source(ReportKind::Buffered, 3, 0),
        source(ReportKind::Unbuffered, 4, 1),
    ];
    let channel = Arc::new(MmsChannel {
        id: previous.id,
        name: previous.name.clone(),
        driver_id: previous.driver_id,
        collection_type: CollectionType::Report,
        report_type: previous.report_type,
        period: None,
        status: previous.status,
        connection_policy: previous.connection_policy.clone(),
        config,
    });
    ctx.runtime_channel = Arc::clone(&channel) as Arc<dyn RuntimeChannel>;
    Ok((ctx, ingress))
}

fn two_source_report_handle(
    port: u16,
    buffered_policy: ReservationPolicy,
) -> AnyhowResult<(MmsHandle, Arc<Ingress>)> {
    let (ctx, ingress) = two_source_report_context(port, buffered_policy)?;
    let channel = Arc::clone(&ctx.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    let catalog = Arc::new(MmsCatalog::new(&ctx, &channel)?);
    Ok((
        MmsHandle::new(
            channel,
            catalog,
            Arc::clone(&ingress) as Arc<dyn SampleIngress>,
            ctx.pending_ingress.clone(),
        ),
        ingress,
    ))
}

async fn report_link(port: u16, handle: &MmsHandle) -> AnyhowResult<(Link, Instant)> {
    let stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let mut link = Link::new(
        MeteredStream::new(stream, Arc::new(NoopSouthwardTransportMeter)),
        &handle.channel.config,
        GENERATION.session_epoch.get(),
        5000,
    )?;
    let cancel = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    link.establish(
        &handle.channel.config,
        Purpose::Acquisition(handle.channel.collection_type),
        deadline,
        &cancel,
    )
    .await?;
    Ok((link, deadline))
}

async fn report_source_preflight(
    port: u16,
    kind: ReportKind,
    reservation: ReservationPolicy,
) -> AnyhowResult<DriverResult<()>> {
    let (handle, _) = report_handle(port, kind, reservation)?;
    let (mut link, deadline) = report_link(port, &handle).await?;
    let cancel = CancellationToken::new();
    Ok(session::verify(&mut link, &handle, deadline, &cancel)
        .await
        .map(|_| ()))
}

fn captured_report_vector(name: &str) -> AnyhowResult<Vec<u8>> {
    let capture = include_str!(
        "../../../../ng-gateway-protocols/iec61850/tests/fixtures/mms_peer_r1_vectors.txt"
    );
    let encoded = capture
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")))
        .context("independent MMS vector is missing")?;
    if encoded.len() % 2 != 0 {
        return Err(anyhow!("independent MMS vector has odd hexadecimal length"));
    }
    encoded
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let text = std_str::from_utf8(pair)?;
            Ok(u8::from_str_radix(text, 16)?)
        })
        .collect()
}

#[test]
fn report_before_enable_write_bytes_is_rejected_then_retained_when_sent() -> AnyhowResult<()> {
    let (handle, _) = report_handle(102, ReportKind::Unbuffered, ReservationPolicy::UrUnreserved)?;
    let attributes = captured_report_vector("urcb_attributes_ed2_response")?;
    let specification = match mms::decode(
        &attributes,
        MmsLimits::default(),
        &mut association::budget()?,
    )? {
        Pdu::Response {
            service: Response::GetVariableAccessAttributes { specification, .. },
            ..
        } => specification,
        other => return Err(anyhow!("unexpected URCB type vector: {other:?}")),
    };
    let layout = Layout::from_type(Kind::Unbuffered, &specification)?;
    let read = captured_report_vector("urcb_read_ed2_response")?;
    let pdu = mms::decode(&read, MmsLimits::default(), &mut association::budget()?)?;
    let Pdu::Response {
        service: Response::Read { results, .. },
        ..
    } = &pdu
    else {
        return Err(anyhow!("unexpected URCB read vector"));
    };
    let [AccessResult::Success(value)] = results.as_slice() else {
        return Err(anyhow!("URCB read has no value"));
    };
    let state = layout.read(value)?;
    let projection = ReportProjection::compile(
        vec![Shape::Bits(-13), Shape::Bits(-13), Shape::Signed(8)]
            .into_iter()
            .map(|shape| {
                MemberType::new(Arc::new(shape), &[], &handle.channel.config.limits, &mut 0)
            })
            .collect::<DriverResult<Vec<_>>>()?,
        &handle.catalog.reports[0],
        &handle.catalog,
        &mut 0,
        &handle.channel.config.limits,
        handle.pending_ingress.clone(),
    )?;
    let mut setup = ReportActivation {
        source_index: 0,
        source_epoch: 1,
        layout,
        activation: Activation::new(
            Arc::clone(&handle.catalog.reports[0].binding),
            &state,
            Policy::UrUnreserved,
        )?,
        projection,
    };
    assert_eq!(
        setup.activation.next_action()?,
        Some(Action::WriteResv(true))
    );
    setup.activation.write_result(true)?;
    assert_eq!(setup.activation.next_action()?, Some(Action::ReadRcb));
    let mut reserved = state;
    reserved.reservation = Some(true);
    setup.activation.readback(&reserved)?;
    assert_eq!(
        setup.activation.next_action()?,
        Some(Action::WriteRptEna(true))
    );
    let raw = captured_report_vector("information_report_urcb_ed2")?;
    let mut early = EarlyReports::default();
    let frame = UnconfirmedFrame::decode(&raw, MmsLimits::default(), &mut association::budget()?)?;
    assert!(report_owner::route_report(
        frame,
        Utc::now(),
        None,
        slice::from_ref(&setup),
        &handle.catalog,
        &handle.channel.config.limits,
        &mut early,
    )
    .is_err());
    let frame = UnconfirmedFrame::decode(&raw, MmsLimits::default(), &mut association::budget()?)?;
    report_owner::route_report(
        frame,
        Utc::now(),
        Some(0),
        slice::from_ref(&setup),
        &handle.catalog,
        &handle.channel.config.limits,
        &mut early,
    )?;
    assert_eq!(early.frames.len(), 1);
    assert_eq!(early.frames[0].raw.as_ref(), raw.as_slice());
    let frame = UnconfirmedFrame::decode(&raw, MmsLimits::default(), &mut association::budget()?)?;
    let mut wrong_type = report::decode(frame.into_report(), 3, ReportLimits::default())?;
    wrong_type.members[0].value = AccessResult::Success(Data::Integer(1));
    assert!(matches!(
        setup.projection.validate_payload(&wrong_type),
        Err(DriverError::CodecError(_))
    ));
    Ok(())
}

/// The fixed Ed1 publisher has no ResvTms field. Timed reservation starts with the Ed2 model.
fn buffered_reservation(edition: &str) -> Option<ReservationPolicy> {
    match edition {
        "ed1" => Some(ReservationPolicy::BrImplicitNoReservationField),
        "ed2" | "ed21" => Some(ReservationPolicy::BrTimed { seconds: 60 }),
        _ => None,
    }
}

#[tokio::test]
#[ignore = "requires fixed-commit external Ed1/Ed2/Ed2.1 reporting peers"]
async fn reference_peer_report_source_preflight_checks_actual_edition_capabilities(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_PREFLIGHT_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("report preflight peer must use loopback"));
    }
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    let valid = buffered_reservation(&edition).context("unsupported report peer edition")?;
    report_source_preflight(address.port(), ReportKind::Buffered, valid).await??;
    report_source_preflight(
        address.port(),
        ReportKind::Unbuffered,
        ReservationPolicy::UrUnreserved,
    )
    .await??;
    let wrong = match edition.as_str() {
        "ed1" => ReservationPolicy::BrTimed { seconds: 60 },
        _ => ReservationPolicy::BrImplicitNoReservationField,
    };
    assert!(matches!(
        report_source_preflight(address.port(), ReportKind::Buffered, wrong).await?,
        Err(DriverError::ConfigurationError(_))
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires fresh fixed-commit external Ed1/Ed2/Ed2.1 reporting peers"]
async fn reference_peer_live_rcb_activation_keeps_early_reports_bound() -> AnyhowResult<()> {
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    let buffered_policy =
        buffered_reservation(&edition).context("unsupported report peer edition")?;
    for (key, kind, policy) in [
        (
            "NG_IEC61850_ACTIVATION_BRCB_PEER_ADDR",
            ReportKind::Buffered,
            buffered_policy,
        ),
        (
            "NG_IEC61850_ACTIVATION_URCB_PEER_ADDR",
            ReportKind::Unbuffered,
            ReservationPolicy::UrUnreserved,
        ),
        (
            "NG_IEC61850_ACTIVATION_URCB_NO_GI_PEER_ADDR",
            ReportKind::Unbuffered,
            ReservationPolicy::UrUnreserved,
        ),
    ] {
        let address: SocketAddr = env::var(key)?.parse()?;
        if !address.ip().is_loopback() {
            return Err(anyhow!("RCB activation peer must use loopback"));
        }
        let (handle, ingress) = report_handle(address.port(), kind, policy)?;
        let (mut link, deadline) = report_link(address.port(), &handle).await?;
        let cancel = CancellationToken::new();
        let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
        let mut writer = link.activate()?;
        let mut early = report_owner::activate(
            &mut link,
            &mut writer,
            &mut verified.reports,
            &handle.catalog,
            &handle.channel.config,
            Duration::from_secs(5),
            &cancel,
        )
        .await?;
        assert_eq!(
            verified.reports[0].activation.phase(),
            ActivationPhase::EnabledWithoutBaseline
        );
        assert!(early.frames.len() <= handle.channel.config.limits.max_interleaved_events);
        let mut gi = GiOwner {
            link: &mut link,
            writer: &mut writer,
            setups: &verified.reports,
            catalog: &handle.catalog,
            channel: &handle.channel.config,
            early: &mut early,
            active: &mut [],
            ingress: handle.ingress.as_ref(),
            generation: GENERATION,
            cancel: &cancel,
        };
        let evidence = gi.request(0).await?;
        assert_eq!(evidence.gate.state(), State::ReadyForHost);
        assert!(!evidence.candidate.is_empty());
        assert!(evidence.history.len() >= evidence.candidate.len());
        let candidate = evidence.history[evidence.candidate.start].clone();
        let mut active = evidence.admit_baseline(
            &verified.reports[0],
            &handle.catalog,
            handle.ingress.as_ref(),
            GENERATION,
        )?;
        assert_eq!(active.source_index, 0);
        let context = ReportStreamContext {
            setups: &verified.reports,
            catalog: &handle.catalog,
            ingress: handle.ingress.as_ref(),
            generation: GENERATION,
            limits: &handle.channel.config.limits,
            codec_limits: link.codec_limits(),
        };
        let captured = ingress
            .accepted
            .lock()
            .map_err(|_| anyhow!("ingress poisoned"))?;
        assert_eq!(captured.len(), 1);
        let sample = &samples(&captured[0])[0];
        assert_eq!(sample.freshness, Freshness::Current);
        assert_eq!(sample.origin.source_epoch, Some(1));
        assert!(matches!(sample.value, Some(NGValue::Binary(_))));
        drop(captured);
        let frame = UnconfirmedFrame::decode(
            &candidate,
            MmsLimits::default(),
            &mut association::budget()?,
        )?;
        let mut change = report::decode(frame.into_report(), 3, ReportLimits::default())?;
        let modulus = handle.catalog.reports[0].binding.sequence_modulus();
        let sequence = active
            .order
            .last_sequence(0)
            .context("GI member sequence")?;
        change.sequence_number = Some(u128::from((u32::from(sequence) + 1) % modulus));
        let reason_bits = [0x40];
        for member in &mut change.members {
            member.reason = Some(Reason::try_from(BitStringValue::from(BitString::new(
                2,
                &reason_bits,
            )?))?);
        }
        ActiveSource::apply_complete(
            &mut active.order,
            &mut active.scratch,
            active.source_index,
            active.source_epoch,
            &[change],
            Utc::now(),
            &context,
        )?;
        let patches = ingress
            .patches
            .lock()
            .map_err(|_| anyhow!("patches poisoned"))?;
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].point_id, 3);
        assert_eq!(patches[0].origin.source_epoch, Some(1));
        assert!(matches!(patches[0].value, Some(NGValue::Binary(_))));
        drop(patches);
        let frame = UnconfirmedFrame::decode(
            &candidate,
            MmsLimits::default(),
            &mut association::budget()?,
        )?;
        let mut unsolicited = report::decode(frame.into_report(), 3, ReportLimits::default())?;
        let sequence = active
            .order
            .last_sequence(0)
            .context("live member sequence")?;
        unsolicited.sequence_number = Some(u128::from((u32::from(sequence) + 1) % modulus));
        assert!(ActiveSource::apply_complete(
            &mut active.order,
            &mut active.scratch,
            active.source_index,
            active.source_epoch,
            &[unsolicited],
            Utc::now(),
            &context,
        )
        .is_err());
        assert_eq!(
            ingress
                .patches
                .lock()
                .map_err(|_| anyhow!("patches poisoned"))?
                .len(),
            1
        );
        drop(writer);
        drop(link);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires a fixed-commit external peer emitting live quality changes"]
async fn reference_peer_report_stream_applies_changes_after_gi_and_stops_on_cancel(
) -> AnyhowResult<()> {
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    let buffered_policy =
        buffered_reservation(&edition).context("unsupported report stream peer edition")?;
    let address: SocketAddr = env::var("NG_IEC61850_STREAM_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("report stream peer must use loopback"));
    }
    for (kind, policy) in [
        (ReportKind::Buffered, buffered_policy),
        (ReportKind::Unbuffered, ReservationPolicy::UrUnreserved),
    ] {
        let (handle, ingress) = report_handle(address.port(), kind, policy)?;
        let (mut link, deadline) = report_link(address.port(), &handle).await?;
        let cancel = CancellationToken::new();
        let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
        let mut writer = link.activate()?;
        let mut early = report_owner::activate(
            &mut link,
            &mut writer,
            &mut verified.reports,
            &handle.catalog,
            &handle.channel.config,
            Duration::from_secs(5),
            &cancel,
        )
        .await?;
        let evidence = {
            let mut gi = GiOwner {
                link: &mut link,
                writer: &mut writer,
                setups: &verified.reports,
                catalog: &handle.catalog,
                channel: &handle.channel.config,
                early: &mut early,
                active: &mut [],
                ingress: handle.ingress.as_ref(),
                generation: GENERATION,
                cancel: &cancel,
            };
            gi.request(0).await?
        };
        let active = evidence.admit_baseline(
            &verified.reports[0],
            &handle.catalog,
            handle.ingress.as_ref(),
            GENERATION,
        )?;
        let mut sources = [active];
        let stream_cancel = CancellationToken::new();
        let context = ReportStreamContext {
            setups: &verified.reports,
            catalog: &handle.catalog,
            ingress: handle.ingress.as_ref(),
            generation: GENERATION,
            limits: &handle.channel.config.limits,
            codec_limits: link.codec_limits(),
        };
        let mut controls = closed_control_queue();
        let parameter_shapes = BTreeMap::new();
        let policy = ReportStreamPolicy {
            channel: &handle.channel,
            parameters: &parameter_shapes,
            controls: &verified.controls,
        };
        let mut running = Box::pin(report_stream::run(
            &mut link,
            &mut writer,
            &mut sources,
            &context,
            &policy,
            Incoming {
                controls: &mut controls,
            },
            &stream_cancel,
        ));
        let observed = async {
            loop {
                if ingress
                    .patches
                    .lock()
                    .map_err(|_| anyhow!("patches poisoned"))?
                    .len()
                    >= 2
                {
                    return Ok::<(), AnyhowError>(());
                }
                ingress.changed.notified().await;
            }
        };
        tokio::select! {
            outcome = &mut running => return Err(anyhow!("report stream ended before two live changes: {outcome:?}")),
            result = timeout(Duration::from_secs(8), observed) => result??,
        }
        stream_cancel.cancel();
        running.await?;
        let patches = ingress
            .patches
            .lock()
            .map_err(|_| anyhow!("patches poisoned"))?;
        assert!(patches.len() >= 2);
        for patch in patches.iter() {
            assert_eq!(patch.point_id, 3);
            assert_eq!(patch.origin.source_epoch, Some(1));
            assert!(matches!(patch.value, Some(NGValue::Binary(_))));
        }
        drop(patches);
        drop(writer);
        drop(link);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires fixed-commit external Ed1/Ed2/Ed2.1 peers generating real segmented reports"]
async fn reference_peer_segmented_gi_admits_only_after_the_final_network_fragment(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_SEGMENT_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("segmented report peer must use loopback"));
    }
    let (handle, ingress) = segmented_report_handle(
        address.port(),
        ReportKind::Unbuffered,
        ReservationPolicy::UrUnreserved,
        Limits::default().report_segment_timeout_ms,
    )?;
    let (mut link, deadline) = report_link(address.port(), &handle).await?;
    let cancel = CancellationToken::new();
    let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
    let mut writer = link.activate()?;
    let mut early = report_owner::activate(
        &mut link,
        &mut writer,
        &mut verified.reports,
        &handle.catalog,
        &handle.channel.config,
        Duration::from_secs(5),
        &cancel,
    )
    .await?;
    let evidence = {
        let mut owner = GiOwner {
            link: &mut link,
            writer: &mut writer,
            setups: &verified.reports,
            catalog: &handle.catalog,
            channel: &handle.channel.config,
            early: &mut early,
            active: &mut [],
            ingress: handle.ingress.as_ref(),
            generation: GENERATION,
            cancel: &cancel,
        };
        owner.request(0).await?
    };
    assert!(
        evidence.candidate.len() >= 2,
        "the peer sent no segmented GI"
    );
    assert!(ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("baselines poisoned"))?
        .is_empty());
    let mut included = [false; 10];
    let mut sequence = None;
    let mut timestamp = None;
    let frames = &evidence.history[evidence.candidate.clone()];
    for (index, raw) in frames.iter().enumerate() {
        assert!(raw.len() <= handle.channel.config.limits.max_pdu_bytes);
        let frame =
            UnconfirmedFrame::decode(raw, link.codec_limits(), &mut association::budget()?)?;
        let report = report::decode(frame.into_report(), included.len(), ReportLimits::default())?;
        assert!(report.options.segmentation);
        assert_eq!(report.sub_sequence_number, Some(u16::try_from(index)?));
        assert_eq!(report.more_segments_follow, Some(index + 1 < frames.len()));
        assert_eq!(report.id, "LLN0$RP$segURCB");
        if let Some(previous) = sequence {
            assert_eq!(report.sequence_number, Some(previous));
        } else {
            sequence = report.sequence_number;
        }
        if let Some(previous) = timestamp {
            assert_eq!(report.time_of_entry, Some(previous));
        } else {
            timestamp = report.time_of_entry;
        }
        for member in report.members {
            assert!(!included[member.index], "a data-set member appeared twice");
            assert!(member
                .reason
                .as_ref()
                .is_some_and(|reason| reason.general_interrogation));
            included[member.index] = true;
        }
    }
    assert!(included.iter().all(|member| *member));
    let active = evidence.admit_baseline(
        &verified.reports[0],
        &handle.catalog,
        handle.ingress.as_ref(),
        GENERATION,
    )?;
    assert_eq!(active.source_index, 0);
    let accepted = ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("baselines poisoned"))?;
    assert_eq!(accepted.len(), 1);
    let [sample] = samples(&accepted[0]) else {
        return Err(anyhow!("segmented GI produced an incomplete baseline"));
    };
    assert_eq!(sample.freshness, Freshness::Current);
    assert_eq!(sample.origin.source_epoch, Some(1));
    drop(accepted);
    drop(writer);
    drop(link);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a fixed-commit external peer generating buffered segmented GI reports"]
async fn reference_peer_segmented_brcb_gi_preserves_entry_identity_across_fragments(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_SEGMENT_BRCB_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("segmented BRCB peer must use loopback"));
    }
    let policy = buffered_reservation(&env::var("NG_IEC61850_PEER_EDITION")?)
        .context("unsupported segmented BRCB peer edition")?;
    let (handle, ingress) = segmented_report_handle(
        address.port(),
        ReportKind::Buffered,
        policy,
        Limits::default().report_segment_timeout_ms,
    )?;
    let (mut link, deadline) = report_link(address.port(), &handle).await?;
    let cancel = CancellationToken::new();
    let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
    let mut writer = link.activate()?;
    let mut early = report_owner::activate(
        &mut link,
        &mut writer,
        &mut verified.reports,
        &handle.catalog,
        &handle.channel.config,
        Duration::from_secs(5),
        &cancel,
    )
    .await?;
    let evidence = {
        let mut owner = GiOwner {
            link: &mut link,
            writer: &mut writer,
            setups: &verified.reports,
            catalog: &handle.catalog,
            channel: &handle.channel.config,
            early: &mut early,
            active: &mut [],
            ingress: handle.ingress.as_ref(),
            generation: GENERATION,
            cancel: &cancel,
        };
        owner.request(0).await?
    };
    assert!(
        evidence.candidate.len() >= 2,
        "the BRCB GI was not segmented"
    );
    assert!(ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("baselines poisoned"))?
        .is_empty());
    let mut metadata = None;
    let mut included = [false; 10];
    let frames = &evidence.history[evidence.candidate.clone()];
    for (index, raw) in frames.iter().enumerate() {
        let frame =
            UnconfirmedFrame::decode(raw, link.codec_limits(), &mut association::budget()?)?;
        let report = report::decode(frame.into_report(), included.len(), ReportLimits::default())?;
        assert_eq!(report.id, "LLN0$RP$segBRCB");
        assert!(report.options.segmentation);
        assert!(report.options.entry_id && report.options.buffer_overflow);
        assert_eq!(report.sub_sequence_number, Some(u16::try_from(index)?));
        assert_eq!(report.more_segments_follow, Some(index + 1 < frames.len()));
        let current = (
            report.sequence_number.context("BRCB SqNum missing")?,
            report.time_of_entry.context("BRCB TimeOfEntry missing")?,
            report
                .entry_id
                .context("BRCB EntryID missing")?
                .into_owned(),
            report.buffer_overflow.context("BRCB BufOvfl missing")?,
        );
        assert!(!current.3, "overflowed BRCB GI cannot establish Current");
        if let Some(previous) = &metadata {
            assert_eq!(previous, &current, "BRCB segment identity drifted");
        } else {
            metadata = Some(current);
        }
        for member in report.members {
            assert!(!included[member.index]);
            assert!(member
                .reason
                .as_ref()
                .is_some_and(|reason| reason.general_interrogation));
            included[member.index] = true;
        }
    }
    assert!(included.iter().all(|member| *member));
    evidence.admit_baseline(
        &verified.reports[0],
        &handle.catalog,
        handle.ingress.as_ref(),
        GENERATION,
    )?;
    let accepted = ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("baselines poisoned"))?;
    assert_eq!(accepted.len(), 1);
    assert_eq!(samples(&accepted[0])[0].freshness, Freshness::Current);
    drop(accepted);
    drop(writer);
    drop(link);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a separate fixed-commit Ed2/Ed2.1 BRCB peer with two live associations"]
async fn reference_peer_positive_timed_reservation_does_not_let_a_second_client_take_the_brcb(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_BUSY_BRCB_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("busy BRCB peer must use loopback"));
    }
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    if !matches!(edition.as_str(), "ed2" | "ed21") {
        return Err(anyhow!("timed-reservation peer requires Ed2 or Ed2.1"));
    }
    let policy = ReservationPolicy::BrTimed { seconds: 60 };
    let (first_handle, _) = segmented_report_handle(
        address.port(),
        ReportKind::Buffered,
        policy,
        Limits::default().report_segment_timeout_ms,
    )?;
    let (mut first, first_deadline) = report_link(address.port(), &first_handle).await?;
    let reserve = Request::Write {
        access: VariableAccess::Explicit(
            vec![ObjectName::Domain {
                domain: Cow::Borrowed("SampleIEDDevice1"),
                item: Cow::Borrowed("LLN0$BR$segBRCB$ResvTms"),
            }]
            .into_iter()
            .map(Into::into)
            .collect(),
        ),
        values: vec![Data::Integer(60)],
    };
    let cancel = CancellationToken::new();
    let first_response = query_for_report_test(
        &mut first,
        &reserve,
        first_deadline,
        &cancel,
        &first_handle.channel.config.limits,
        |_| Err(association::error("report before BRCB reservation")),
    )
    .await?;
    assert!(matches!(
        mms::decode(
            &first_response,
            first.codec_limits(),
            &mut association::budget()?
        )?,
        CodecPdu::Response {
            service: CodecResponse::Write { results },
            ..
        } if results == [WriteResult::Success]
    ));
    let (second_handle, ingress) = segmented_report_handle(
        address.port(),
        ReportKind::Buffered,
        policy,
        Limits::default().report_segment_timeout_ms,
    )?;
    let (mut second, second_deadline) = report_link(address.port(), &second_handle).await?;
    let verified = session::verify(&mut second, &second_handle, second_deadline, &cancel).await?;
    assert_eq!(verified.reports.len(), 1);
    let second_response = query_for_report_test(
        &mut second,
        &reserve,
        second_deadline,
        &cancel,
        &second_handle.channel.config.limits,
        |_| Err(association::error("report before BRCB use")),
    )
    .await?;
    assert!(matches!(
        mms::decode(
            &second_response,
            second.codec_limits(),
            &mut association::budget()?
        )?,
        CodecPdu::Response {
            service: CodecResponse::Write { results },
            ..
        } if results == [WriteResult::Failure(AccessError::TemporarilyUnavailable)]
    ));
    assert!(ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("poisoned"))?
        .is_empty());
    drop(second);
    drop(first);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a separate fixed-commit peer generating real segmented GI reports"]
async fn reference_peer_missing_first_network_gi_segment_never_admits_current() -> AnyhowResult<()>
{
    let address: SocketAddr = env::var("NG_IEC61850_SEGMENT_LOSS_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("segmented-loss peer must use loopback"));
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_port = listener.local_addr()?.port();
    let (shutdown_sender, mut shutdown_receiver) = oneshot::channel::<()>();
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(address).await?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let gi_started = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicUsize::new(0));
        let upstream_started = Arc::clone(&gi_started);
        let upstream_requests = Arc::clone(&requests);
        let upstream = tokio::spawn(async move {
            loop {
                let frame = match read_tpkt(&mut client_reader).await {
                    Ok(frame) => frame,
                    Err(cause)
                        if cause.downcast_ref::<IoError>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
                            )
                        }) =>
                    {
                        break;
                    }
                    Err(cause) => return Err(cause),
                };
                if frame.windows(b"$GI".len()).any(|part| part == b"$GI") {
                    upstream_requests.fetch_add(1, Ordering::AcqRel);
                    upstream_started.store(true, Ordering::Release);
                }
                server_writer.write_all(&frame).await?;
            }
            Ok::<(), AnyhowError>(())
        });
        let mut reports = 0usize;
        let mut dropped = 0usize;
        loop {
            let frame = tokio::select! {
                biased;
                _ = &mut shutdown_receiver => break,
                result = read_tpkt(&mut server_reader) => result?,
            };
            if gi_started.load(Ordering::Acquire)
                && frame
                    .windows(b"LLN0$RP$segURCB".len())
                    .any(|part| part == b"LLN0$RP$segURCB")
            {
                reports += 1;
                if dropped == 0 {
                    dropped = 1;
                    continue;
                }
            }
            if let Err(cause) = client_writer.write_all(&frame).await {
                if matches!(
                    cause.kind(),
                    StdErrorKind::BrokenPipe | StdErrorKind::ConnectionReset
                ) {
                    break;
                }
                return Err(cause.into());
            }
        }
        upstream.abort();
        let _ = upstream.await;
        Ok::<(usize, usize, usize), AnyhowError>((
            requests.load(Ordering::Acquire),
            reports,
            dropped,
        ))
    });

    let (handle, ingress) = segmented_report_handle(
        proxy_port,
        ReportKind::Unbuffered,
        ReservationPolicy::UrUnreserved,
        Limits::default().report_segment_timeout_ms,
    )?;
    let (mut link, deadline) = report_link(proxy_port, &handle).await?;
    let cancel = CancellationToken::new();
    let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
    let mut writer = link.activate()?;
    let mut early = report_owner::activate(
        &mut link,
        &mut writer,
        &mut verified.reports,
        &handle.catalog,
        &handle.channel.config,
        Duration::from_secs(5),
        &cancel,
    )
    .await?;
    let result = {
        let mut owner = GiOwner {
            link: &mut link,
            writer: &mut writer,
            setups: &verified.reports,
            catalog: &handle.catalog,
            channel: &handle.channel.config,
            early: &mut early,
            active: &mut [],
            ingress: handle.ingress.as_ref(),
            generation: GENERATION,
            cancel: &cancel,
        };
        timeout(Duration::from_secs(5), owner.request(0)).await
    };
    drop(writer);
    drop(link);
    let _ = shutdown_sender.send(());
    let (gi_requests, reports, dropped) = proxy.await??;
    assert_eq!(gi_requests, 1, "the proxy did not observe a real GI write");
    assert!(reports >= 2, "the peer did not emit later report segments");
    assert_eq!(dropped, 1, "the proxy did not drop exactly one segment");
    let rejection = match result? {
        Ok(_) => return Err(anyhow!("a missing GI segment became Current")),
        Err(cause) => cause,
    };
    assert!(
        rejection.to_string().contains("MissingFirstSegment"),
        "unexpected GI failure: {rejection}"
    );
    assert!(ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("baselines poisoned"))?
        .is_empty());
    Ok(())
}

#[derive(Clone, Copy)]
enum OmittedBrcbSegment {
    Middle,
    Final,
}

async fn buffered_gi_segment_loss(
    address: SocketAddr,
    policy: ReservationPolicy,
    omitted: OmittedBrcbSegment,
) -> AnyhowResult<()> {
    if !address.ip().is_loopback() {
        return Err(anyhow!("buffered segment-loss peer must use loopback"));
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_port = listener.local_addr()?.port();
    let (shutdown_sender, mut shutdown_receiver) = oneshot::channel::<()>();
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(address).await?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let gi_started = Arc::new(AtomicBool::new(false));
        let gi_requests = Arc::new(AtomicUsize::new(0));
        let upstream_started = Arc::clone(&gi_started);
        let upstream_requests = Arc::clone(&gi_requests);
        let upstream = tokio::spawn(async move {
            loop {
                let frame = match read_tpkt(&mut client_reader).await {
                    Ok(frame) => frame,
                    Err(cause)
                        if cause.downcast_ref::<IoError>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
                            )
                        }) =>
                    {
                        break
                    }
                    Err(cause) => return Err(cause),
                };
                if frame.windows(b"$GI".len()).any(|part| part == b"$GI") {
                    upstream_requests.fetch_add(1, Ordering::AcqRel);
                    upstream_started.store(true, Ordering::Release);
                }
                server_writer.write_all(&frame).await?;
            }
            Ok::<(), AnyhowError>(())
        });
        let mut reassembly = Reassembler::new(TransportLimits::default())?;
        let mut segments = 0usize;
        let mut dropped = 0usize;
        let mut later = 0usize;
        loop {
            let frame = tokio::select! {
                biased;
                _ = &mut shutdown_receiver => break,
                result = read_tpkt(&mut server_reader) => result?,
            };
            let observed = report_segment_in_tpkt(&frame, &mut reassembly, "LLN0$RP$segBRCB")?;
            if let Some(segment) = observed.filter(|segment| {
                gi_started.load(Ordering::Acquire) && segment.general_interrogation
            }) {
                if !segment.segmented || segment.sub_sequence != Some(u16::try_from(segments)?) {
                    return Err(anyhow!("buffered GI segment order is invalid"));
                }
                segments += 1;
                let selected = match omitted {
                    OmittedBrcbSegment::Middle => {
                        segment.sub_sequence == Some(1) && segment.more == Some(true)
                    }
                    OmittedBrcbSegment::Final => segment.more == Some(false),
                };
                if selected {
                    dropped += 1;
                    continue;
                }
                if segment.sub_sequence.is_some_and(|number| number >= 2) {
                    later += 1;
                }
            }
            if let Err(cause) = client_writer.write_all(&frame).await {
                if matches!(
                    cause.kind(),
                    StdErrorKind::BrokenPipe | StdErrorKind::ConnectionReset
                ) {
                    break;
                }
                return Err(cause.into());
            }
        }
        upstream.abort();
        let _ = upstream.await;
        Ok::<(usize, usize, usize, usize), AnyhowError>((
            gi_requests.load(Ordering::Acquire),
            segments,
            dropped,
            later,
        ))
    });

    let (handle, ingress) = segmented_report_handle(proxy_port, ReportKind::Buffered, policy, 250)?;
    let (mut link, deadline) = report_link(proxy_port, &handle).await?;
    let cancel = CancellationToken::new();
    let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
    let mut writer = link.activate()?;
    let mut early = report_owner::activate(
        &mut link,
        &mut writer,
        &mut verified.reports,
        &handle.catalog,
        &handle.channel.config,
        Duration::from_secs(5),
        &cancel,
    )
    .await?;
    let result = {
        let mut owner = GiOwner {
            link: &mut link,
            writer: &mut writer,
            setups: &verified.reports,
            catalog: &handle.catalog,
            channel: &handle.channel.config,
            early: &mut early,
            active: &mut [],
            ingress: handle.ingress.as_ref(),
            generation: GENERATION,
            cancel: &cancel,
        };
        timeout(Duration::from_secs(5), owner.request(0)).await
    };
    drop(writer);
    drop(link);
    let _ = shutdown_sender.send(());
    let (gi_requests, segments, dropped, later) = proxy.await??;
    assert_eq!(gi_requests, 1);
    assert!(
        segments >= 3,
        "the peer did not emit a middle and final segment"
    );
    assert_eq!(dropped, 1, "the proxy did not omit exactly one segment");
    if matches!(omitted, OmittedBrcbSegment::Middle) {
        assert!(later >= 1, "no later segment exposed the missing middle");
    }
    let rejection = match result? {
        Ok(_) => return Err(anyhow!("an incomplete buffered GI became Current")),
        Err(cause) => cause,
    };
    let expected = match omitted {
        OmittedBrcbSegment::Middle => "SegmentGap",
        OmittedBrcbSegment::Final => "Expired",
    };
    assert!(
        rejection.to_string().contains(expected),
        "unexpected buffered GI failure: {rejection}"
    );
    assert!(ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("baselines poisoned"))?
        .is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "requires a separate fixed-commit BRCB peer for a real missing middle segment"]
async fn reference_peer_missing_middle_brcb_gi_segment_never_admits_current() -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_BRCB_MIDDLE_LOSS_ADDR")?.parse()?;
    let policy = buffered_reservation(&env::var("NG_IEC61850_PEER_EDITION")?)
        .context("unsupported buffered loss peer edition")?;
    buffered_gi_segment_loss(address, policy, OmittedBrcbSegment::Middle).await
}

#[tokio::test]
#[ignore = "requires a separate fixed-commit BRCB peer for a real missing final segment"]
async fn reference_peer_missing_final_brcb_gi_segment_expires_without_current() -> AnyhowResult<()>
{
    let address: SocketAddr = env::var("NG_IEC61850_BRCB_FINAL_LOSS_ADDR")?.parse()?;
    let policy = buffered_reservation(&env::var("NG_IEC61850_PEER_EDITION")?)
        .context("unsupported buffered loss peer edition")?;
    buffered_gi_segment_loss(address, policy, OmittedBrcbSegment::Final).await
}

#[tokio::test]
#[ignore = "requires a fixed-commit BRCB peer with a deliberately bounded report buffer"]
async fn reference_peer_real_brcb_buffer_overflow_ends_the_current_source() -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_BRCB_OVERFLOW_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("overflow peer must use loopback"));
    }
    let pid: u32 = env::var("NG_IEC61850_BRCB_OVERFLOW_PEER_PID")?.parse()?;
    if pid == 0 || pid == process::id() {
        return Err(anyhow!("overflow peer process identity is invalid"));
    }
    let policy = buffered_reservation(&env::var("NG_IEC61850_PEER_EDITION")?)
        .context("unsupported overflow peer edition")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_port = listener.local_addr()?.port();
    let (pause_sender, mut pause_receiver) = oneshot::channel::<()>();
    let (paused_sender, paused_receiver) = oneshot::channel::<()>();
    let (resume_sender, mut resume_receiver) = oneshot::channel::<()>();
    let (shutdown_sender, mut shutdown_receiver) = oneshot::channel::<()>();
    let overflow_seen = Arc::new(AtomicBool::new(false));
    let overflow_changed = Arc::new(Notify::new());
    let proxy_seen = Arc::clone(&overflow_seen);
    let proxy_changed = Arc::clone(&overflow_changed);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(address).await?;
        SockRef::from(&server).set_recv_buffer_size(1024)?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let upstream =
            tokio::spawn(async move { io::copy(&mut client_reader, &mut server_writer).await });
        let mut reassembly = Reassembler::new(TransportLimits::default())?;
        let mut paused = false;
        let mut paused_sender = Some(paused_sender);
        let mut report_frames = 0usize;
        let mut overflow_frames = 0usize;
        loop {
            let packet = tokio::select! {
                biased;
                _ = &mut shutdown_receiver => break,
                result = &mut pause_receiver, if !paused => {
                    result?;
                    paused = true;
                    paused_sender.take().ok_or_else(|| anyhow!("proxy pause repeated"))?
                        .send(()).map_err(|_| anyhow!("overflow test stopped before pause"))?;
                    tokio::select! {
                        biased;
                        _ = &mut shutdown_receiver => break,
                        result = &mut resume_receiver => result?,
                    }
                    continue;
                }
                result = read_tpkt(&mut server_reader) => result?,
            };
            if let Some(segment) =
                report_segment_in_tpkt(&packet, &mut reassembly, "LLN0$RP$segBRCB")?
            {
                report_frames += 1;
                if segment.buffer_overflow == Some(true) {
                    overflow_frames += 1;
                    proxy_seen.store(true, Ordering::Release);
                    proxy_changed.notify_one();
                }
            }
            if let Err(cause) = client_writer.write_all(&packet).await {
                if matches!(
                    cause.kind(),
                    StdErrorKind::BrokenPipe | StdErrorKind::ConnectionReset
                ) {
                    break;
                }
                return Err(cause.into());
            }
        }
        upstream.abort();
        let _ = upstream.await;
        Ok::<(usize, usize), AnyhowError>((report_frames, overflow_frames))
    });

    let (handle, ingress) = segmented_report_handle(
        proxy_port,
        ReportKind::Buffered,
        policy,
        Limits::default().report_segment_timeout_ms,
    )?;
    let (mut link, deadline) = report_link(proxy_port, &handle).await?;
    let cancel = CancellationToken::new();
    let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
    let mut writer = link.activate()?;
    let (ready_sender, ready_receiver) = oneshot::channel();
    let mut readiness = Some(ready_sender);
    let mut controls = closed_control_queue();
    let mut running = Box::pin(session::run_reporting(
        &mut link,
        &mut writer,
        &mut verified,
        &handle,
        &mut controls,
        ReportOwnerEpoch {
            generation: GENERATION,
            cancel: &cancel,
        },
        &mut readiness,
    ));
    let control = async {
        ready_receiver.await??;
        let baseline_count = ingress
            .accepted
            .lock()
            .map_err(|_| anyhow!("baselines poisoned"))?
            .len();
        assert_eq!(baseline_count, 1);
        pause_sender
            .send(())
            .map_err(|_| anyhow!("overflow proxy stopped before pause"))?;
        timeout(Duration::from_secs(2), paused_receiver).await??;
        let signalled = Command::new("kill")
            .arg("-USR1")
            .arg(pid.to_string())
            .status()?;
        if !signalled.success() {
            return Err(anyhow!("failed to trigger the isolated overflow peer"));
        }
        time::sleep(Duration::from_secs(5)).await;
        resume_sender
            .send(())
            .map_err(|_| anyhow!("overflow proxy stopped before resume"))?;
        timeout(Duration::from_secs(10), async {
            loop {
                if overflow_seen.load(Ordering::Acquire) {
                    return;
                }
                overflow_changed.notified().await;
            }
        })
        .await?;
        Ok::<(), AnyhowError>(())
    };
    let outcome = timeout(Duration::from_secs(20), async {
        tokio::join!(&mut running, control)
    })
    .await;
    cancel.cancel();
    drop(running);
    let _ = shutdown_sender.send(());
    drop(writer);
    drop(link);
    let (report_frames, overflow_frames) = proxy.await??;
    let (owner_result, control_result) = outcome.map_err(|cause| {
        anyhow!("overflow test deadline elapsed after {report_frames} report frames: {cause}")
    })?;
    assert!(
        overflow_frames > 0,
        "the independent peer emitted no BufOvfl=true report among {report_frames} frames; owner={owner_result:?}; control={control_result:?}"
    );
    control_result?;
    let failure = owner_result
        .err()
        .ok_or_else(|| anyhow!("overflowed BRCB remained Current"))?;
    assert!(
        failure.to_string().contains("BufferOverflow"),
        "unexpected BRCB overflow result: {failure}"
    );
    Ok(())
}

async fn segmented_change_waits_for_final_network_fragment(
    address: SocketAddr,
    peer_pid: u32,
    kind: ReportKind,
    policy: ReservationPolicy,
    expected_report_id: &'static str,
) -> AnyhowResult<()> {
    if !address.ip().is_loopback() {
        return Err(anyhow!("segmented stream peer must use loopback"));
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_port = listener.local_addr()?.port();
    let baseline_ready = Arc::new(AtomicBool::new(false));
    let proxy_ready = Arc::clone(&baseline_ready);
    let (held_sender, held_receiver) = oneshot::channel::<()>();
    let (release_sender, mut release_receiver) = oneshot::channel::<()>();
    let (shutdown_sender, mut shutdown_receiver) = oneshot::channel::<()>();
    let buffered = matches!(kind, ReportKind::Buffered);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(address).await?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let upstream =
            tokio::spawn(async move { io::copy(&mut client_reader, &mut server_writer).await });
        let mut reassembly = Reassembler::new(TransportLimits::default())?;
        let mut sequence = None;
        let mut fragments = 0usize;
        let mut buffered_metadata = None;
        let mut held_sender = Some(held_sender);
        loop {
            let packet = tokio::select! {
                biased;
                _ = &mut shutdown_receiver => break,
                result = read_tpkt(&mut server_reader) => result?,
            };
            if let Some(segment) =
                report_segment_in_tpkt(&packet, &mut reassembly, expected_report_id)?
            {
                if proxy_ready.load(Ordering::Acquire) {
                    if buffered && (sequence.is_none() || sequence == Some(segment.sequence)) {
                        let current = (
                            segment
                                .time_of_entry
                                .context("BRCB change lacks TimeOfEntry")?,
                            segment.entry_id.context("BRCB change lacks EntryID")?,
                            segment
                                .buffer_overflow
                                .context("BRCB change lacks BufOvfl")?,
                        );
                        if current.2 {
                            return Err(anyhow!("overflowed BRCB change cannot update Current"));
                        }
                        if let Some(previous) = &buffered_metadata {
                            if previous != &current {
                                return Err(anyhow!("BRCB change segment metadata drifted"));
                            }
                        } else {
                            buffered_metadata = Some(current);
                        }
                    }
                    if sequence.is_none() {
                        if !segment.segmented
                            || segment.sub_sequence != Some(0)
                            || segment.more != Some(true)
                        {
                            return Err(anyhow!("the first live change was not segmented"));
                        }
                        sequence = Some(segment.sequence);
                        fragments += 1;
                    } else if sequence == Some(segment.sequence) {
                        if !segment.segmented
                            || segment.sub_sequence != Some(u16::try_from(fragments)?)
                        {
                            return Err(anyhow!("live change fragment order is invalid"));
                        }
                        fragments += 1;
                        if segment.more == Some(false) {
                            held_sender
                                .take()
                                .ok_or_else(|| anyhow!("final fragment already held"))?
                                .send(())
                                .map_err(|_| anyhow!("test stopped before the final fragment"))?;
                            tokio::select! {
                                biased;
                                _ = &mut shutdown_receiver => break,
                                result = &mut release_receiver => result?,
                            }
                        }
                    }
                }
            }
            client_writer.write_all(&packet).await?;
        }
        upstream.abort();
        let _ = upstream.await;
        Ok::<usize, AnyhowError>(fragments)
    });

    let (handle, ingress) = segmented_report_handle(
        proxy_port,
        kind,
        policy,
        Limits::default().report_segment_timeout_ms,
    )?;
    let (mut link, deadline) = report_link(proxy_port, &handle).await?;
    let cancel = CancellationToken::new();
    let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
    let mut writer = link.activate()?;
    let (ready_sender, ready_receiver) = oneshot::channel();
    let mut readiness = Some(ready_sender);
    let mut controls = closed_control_queue();
    let mut running = Box::pin(session::run_reporting(
        &mut link,
        &mut writer,
        &mut verified,
        &handle,
        &mut controls,
        ReportOwnerEpoch {
            generation: GENERATION,
            cancel: &cancel,
        },
        &mut readiness,
    ));
    let observed = async {
        ready_receiver.await??;
        {
            let accepted = ingress
                .accepted
                .lock()
                .map_err(|_| anyhow!("baselines poisoned"))?;
            assert_eq!(accepted.len(), 1);
            assert_eq!(samples(&accepted[0])[0].freshness, Freshness::Current);
        }
        baseline_ready.store(true, Ordering::Release);
        if peer_pid == 0 || peer_pid == process::id() {
            return Err(anyhow!("invalid isolated segmented peer PID"));
        }
        let signalled = Command::new("kill")
            .arg("-USR1")
            .arg(peer_pid.to_string())
            .status()?;
        if !signalled.success() {
            return Err(anyhow!("failed to trigger segmented change after GI"));
        }
        timeout(Duration::from_secs(5), held_receiver).await??;
        let patches_before_final = ingress
            .patches
            .lock()
            .map_err(|_| anyhow!("patches poisoned"))?
            .len();
        assert_eq!(patches_before_final, 0);
        release_sender
            .send(())
            .map_err(|_| anyhow!("the segmented report proxy stopped"))?;
        loop {
            let changed = {
                let patches = ingress
                    .patches
                    .lock()
                    .map_err(|_| anyhow!("patches poisoned"))?;
                patches.iter().any(|patch| patch.point_id == 3)
            };
            if changed {
                return Ok::<(), AnyhowError>(());
            }
            ingress.changed.notified().await;
        }
    };
    tokio::select! {
        outcome = &mut running => return Err(anyhow!("segmented report owner stopped before its change: {outcome:?}")),
        result = timeout(Duration::from_secs(8), observed) => result??,
    }
    cancel.cancel();
    running.await?;
    let _ = shutdown_sender.send(());
    drop(writer);
    drop(link);
    let fragments = proxy.await??;
    assert!(fragments >= 2, "the peer emitted no segmented live change");
    Ok(())
}

#[tokio::test]
#[ignore = "requires a fixed-commit peer generating segmented live changes"]
async fn reference_peer_segmented_change_waits_for_the_final_network_fragment() -> AnyhowResult<()>
{
    let address: SocketAddr = env::var("NG_IEC61850_SEGMENT_STREAM_PEER_ADDR")?.parse()?;
    let peer_pid = env::var("NG_IEC61850_SEGMENT_STREAM_PEER_PID")?.parse()?;
    segmented_change_waits_for_final_network_fragment(
        address,
        peer_pid,
        ReportKind::Unbuffered,
        ReservationPolicy::UrUnreserved,
        "LLN0$RP$segURCB",
    )
    .await
}

#[tokio::test]
#[ignore = "requires a fixed-commit peer generating buffered segmented live changes"]
async fn reference_peer_segmented_brcb_change_waits_for_the_final_network_fragment(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_SEGMENT_BRCB_STREAM_PEER_ADDR")?.parse()?;
    let peer_pid = env::var("NG_IEC61850_SEGMENT_BRCB_STREAM_PEER_PID")?.parse()?;
    let policy = buffered_reservation(&env::var("NG_IEC61850_PEER_EDITION")?)
        .context("unsupported buffered stream peer edition")?;
    segmented_change_waits_for_final_network_fragment(
        address,
        peer_pid,
        ReportKind::Buffered,
        policy,
        "LLN0$RP$segBRCB",
    )
    .await
}

#[tokio::test]
#[ignore = "requires a fixed-commit external peer emitting two interleaved RCB streams"]
async fn reference_peer_two_rcbs_keep_the_first_source_live_during_the_second_gi(
) -> AnyhowResult<()> {
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    let buffered_policy =
        buffered_reservation(&edition).context("unsupported two-RCB peer edition")?;
    let address: SocketAddr = env::var("NG_IEC61850_TWO_RCB_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("two-RCB peer must use loopback"));
    }
    let (handle, ingress) = two_source_report_handle(address.port(), buffered_policy)?;
    let (mut link, deadline) = report_link(address.port(), &handle).await?;
    let cancel = CancellationToken::new();
    let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
    let mut writer = link.activate()?;
    let mut early = report_owner::activate(
        &mut link,
        &mut writer,
        &mut verified.reports,
        &handle.catalog,
        &handle.channel.config,
        Duration::from_secs(5),
        &cancel,
    )
    .await?;
    let mut active = Vec::new();
    for source_index in 0..2 {
        if source_index == 1 {
            time::sleep(Duration::from_millis(700)).await;
        }
        let evidence = {
            let mut gi = GiOwner {
                link: &mut link,
                writer: &mut writer,
                setups: &verified.reports,
                catalog: &handle.catalog,
                channel: &handle.channel.config,
                early: &mut early,
                active: &mut active,
                ingress: handle.ingress.as_ref(),
                generation: GENERATION,
                cancel: &cancel,
            };
            gi.request(source_index).await?
        };
        active.push(evidence.admit_baseline(
            &verified.reports[source_index],
            &handle.catalog,
            handle.ingress.as_ref(),
            GENERATION,
        )?);
    }
    assert!(early.frames.is_empty());
    assert!(early.requires_resync.is_empty());
    assert_eq!(
        ingress
            .accepted
            .lock()
            .map_err(|_| anyhow!("baselines poisoned"))?
            .len(),
        2
    );
    {
        let between = ingress
            .patches
            .lock()
            .map_err(|_| anyhow!("patches poisoned"))?;
        assert!(between.iter().any(|patch| patch.point_id == 3));
        assert!(between.iter().all(|patch| patch.point_id == 3));
    }
    let stream_cancel = CancellationToken::new();
    let context = ReportStreamContext {
        setups: &verified.reports,
        catalog: &handle.catalog,
        ingress: handle.ingress.as_ref(),
        generation: GENERATION,
        limits: &handle.channel.config.limits,
        codec_limits: link.codec_limits(),
    };
    let mut controls = closed_control_queue();
    let parameter_shapes = BTreeMap::new();
    let policy = ReportStreamPolicy {
        channel: &handle.channel,
        parameters: &parameter_shapes,
        controls: &verified.controls,
    };
    let mut running = Box::pin(report_stream::run(
        &mut link,
        &mut writer,
        &mut active,
        &context,
        &policy,
        Incoming {
            controls: &mut controls,
        },
        &stream_cancel,
    ));
    let observed = async {
        loop {
            if ingress
                .patches
                .lock()
                .map_err(|_| anyhow!("patches poisoned"))?
                .iter()
                .any(|patch| patch.point_id == 4)
            {
                return Ok::<(), AnyhowError>(());
            }
            ingress.changed.notified().await;
        }
    };
    tokio::select! {
        outcome = &mut running => return Err(anyhow!("two-RCB stream ended before the second source changed: {outcome:?}")),
        result = timeout(Duration::from_secs(8), observed) => result??,
    }
    stream_cancel.cancel();
    running.await?;
    drop(writer);
    drop(link);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a separate fixed-commit peer for the complete report owner"]
async fn reference_peer_full_report_owner_stays_live_after_both_gi_baselines() -> AnyhowResult<()> {
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    let buffered_policy =
        buffered_reservation(&edition).context("unsupported report owner peer edition")?;
    let address: SocketAddr = env::var("NG_IEC61850_OWNER_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("report owner peer must use loopback"));
    }
    let (handle, ingress) = two_source_report_handle(address.port(), buffered_policy)?;
    let (mut link, deadline) = report_link(address.port(), &handle).await?;
    let cancel = CancellationToken::new();
    let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
    let mut writer = link.activate()?;
    let (ready_sender, ready_receiver) = oneshot::channel();
    let mut readiness = Some(ready_sender);
    let mut controls = closed_control_queue();
    let mut running = Box::pin(session::run_reporting(
        &mut link,
        &mut writer,
        &mut verified,
        &handle,
        &mut controls,
        ReportOwnerEpoch {
            generation: GENERATION,
            cancel: &cancel,
        },
        &mut readiness,
    ));
    let observed = async {
        ready_receiver.await??;
        assert_eq!(
            ingress
                .accepted
                .lock()
                .map_err(|_| anyhow!("baselines poisoned"))?
                .len(),
            2
        );
        loop {
            let complete = {
                let baselines = ingress
                    .accepted
                    .lock()
                    .map_err(|_| anyhow!("baselines poisoned"))?;
                let patches = ingress
                    .patches
                    .lock()
                    .map_err(|_| anyhow!("patches poisoned"))?;
                baselines.len() == 2
                    && patches.iter().any(|patch| patch.point_id == 3)
                    && patches.iter().any(|patch| patch.point_id == 4)
            };
            if complete {
                return Ok::<(), AnyhowError>(());
            }
            ingress.changed.notified().await;
        }
    };
    tokio::select! {
        outcome = &mut running => return Err(anyhow!("report owner ended before both sources changed: {outcome:?}")),
        result = timeout(Duration::from_secs(12), observed) => result??,
    }
    cancel.cancel();
    running.await?;
    drop(writer);
    drop(link);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a separate fixed-commit peer for live RCB health readback"]
async fn reference_peer_rcb_health_reads_both_sources_while_reports_interleave() -> AnyhowResult<()>
{
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    let buffered_policy =
        buffered_reservation(&edition).context("unsupported RCB health peer edition")?;
    let address: SocketAddr = env::var("NG_IEC61850_HEALTH_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("RCB health peer must use loopback"));
    }
    let (handle, ingress) = two_source_report_handle(address.port(), buffered_policy)?;
    let (mut link, deadline) = report_link(address.port(), &handle).await?;
    let cancel = CancellationToken::new();
    let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
    let mut writer = link.activate()?;
    let mut early = report_owner::activate(
        &mut link,
        &mut writer,
        &mut verified.reports,
        &handle.catalog,
        &handle.channel.config,
        Duration::from_secs(5),
        &cancel,
    )
    .await?;
    let mut active = Vec::new();
    for source_index in 0..2 {
        let evidence = {
            let mut gi = GiOwner {
                link: &mut link,
                writer: &mut writer,
                setups: &verified.reports,
                catalog: &handle.catalog,
                channel: &handle.channel.config,
                early: &mut early,
                active: &mut active,
                ingress: handle.ingress.as_ref(),
                generation: GENERATION,
                cancel: &cancel,
            };
            gi.request(source_index).await?
        };
        active.push(evidence.admit_baseline(
            &verified.reports[source_index],
            &handle.catalog,
            handle.ingress.as_ref(),
            GENERATION,
        )?);
    }
    assert!(early.frames.is_empty());
    time::sleep(Duration::from_millis(700)).await;
    let context = ReportStreamContext {
        setups: &verified.reports,
        catalog: &handle.catalog,
        ingress: handle.ingress.as_ref(),
        generation: GENERATION,
        limits: &handle.channel.config.limits,
        codec_limits: link.codec_limits(),
    };
    let mut co = Vec::new();
    {
        let mut health = Owner {
            link: &mut link,
            writer: &mut writer,
            sources: &mut active,
            context: &context,
            channel: &handle.channel,
            co: &mut co,
            cancel: &cancel,
        };
        health.scan().await?;
        health.scan().await?;
    }
    {
        let patches = ingress
            .patches
            .lock()
            .map_err(|_| anyhow!("patches poisoned"))?;
        assert!(patches.iter().any(|patch| patch.point_id == 3));
        assert!(patches.iter().any(|patch| patch.point_id == 4));
    }
    drop(writer);
    drop(link);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a separate fixed-commit peer and a downstream-loss TCP proxy"]
async fn reference_peer_silent_half_open_expires_the_rcb_health_read() -> AnyhowResult<()> {
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    let buffered_policy =
        buffered_reservation(&edition).context("unsupported health-loss peer edition")?;
    let target: SocketAddr = env::var("NG_IEC61850_HEALTH_LOSS_PEER_ADDR")?.parse()?;
    if !target.ip().is_loopback() {
        return Err(anyhow!("health-loss peer must use loopback"));
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let block = Arc::new(AtomicBool::new(false));
    let forwarded = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let proxy_block = Arc::clone(&block);
    let proxy_forwarded = Arc::clone(&forwarded);
    let proxy_dropped = Arc::clone(&dropped);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(target).await?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let upstream = async {
            loop {
                let frame = match read_tpkt(&mut client_reader).await {
                    Ok(frame) => frame,
                    Err(cause)
                        if cause.downcast_ref::<IoError>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
                            )
                        }) =>
                    {
                        break
                    }
                    Err(cause) => return Err(cause),
                };
                if proxy_block.load(Ordering::Acquire) {
                    proxy_forwarded.fetch_add(1, Ordering::AcqRel);
                }
                if let Err(cause) = server_writer.write_all(&frame).await {
                    if matches!(
                        cause.kind(),
                        StdErrorKind::BrokenPipe | StdErrorKind::ConnectionReset
                    ) {
                        break;
                    }
                    return Err(cause.into());
                }
            }
            Ok::<(), AnyhowError>(())
        };
        let downstream = async {
            loop {
                let frame = match read_tpkt(&mut server_reader).await {
                    Ok(frame) => frame,
                    Err(cause)
                        if cause.downcast_ref::<IoError>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
                            )
                        }) =>
                    {
                        break
                    }
                    Err(cause) => return Err(cause),
                };
                if proxy_block.load(Ordering::Acquire)
                    && proxy_forwarded.load(Ordering::Acquire) > 0
                {
                    proxy_dropped.fetch_add(1, Ordering::AcqRel);
                    continue;
                }
                if let Err(cause) = client_writer.write_all(&frame).await {
                    if matches!(
                        cause.kind(),
                        StdErrorKind::BrokenPipe | StdErrorKind::ConnectionReset
                    ) {
                        break;
                    }
                    return Err(cause.into());
                }
            }
            Ok::<(), AnyhowError>(())
        };
        tokio::try_join!(upstream, downstream)?;
        Ok::<(), AnyhowError>(())
    });
    let (mut init, ingress) = two_source_report_context(port, buffered_policy)?;
    let previous = Arc::clone(&init.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    let mut config = previous.config.clone();
    config.limits.report_health_interval_ms = 1_000;
    config.limits.report_health_scan_timeout_ms = 3_000;
    let channel = Arc::new(MmsChannel {
        id: previous.id,
        name: previous.name.clone(),
        driver_id: previous.driver_id,
        collection_type: previous.collection_type,
        report_type: previous.report_type,
        period: previous.period,
        status: previous.status,
        connection_policy: previous.connection_policy.clone(),
        config,
    });
    init.runtime_channel = Arc::clone(&channel) as Arc<dyn RuntimeChannel>;
    let connector = MmsConnector::new(init).await?;
    let params = SupervisorParams {
        retry_policy: RetryPolicy::no_retry(),
        ..SupervisorParams::default()
    };
    let (supervisor, mut states) = SupervisorLoop::new_noop(
        connector,
        params,
        Some(Arc::clone(&ingress) as Arc<dyn SampleIngress>),
    );
    let supervisor = Arc::new(supervisor);
    let task = Arc::clone(&supervisor).start();
    let observed: AnyhowResult<Arc<ConnectionState>> = async {
        let started = timeout(Duration::from_secs(8), async {
            loop {
                let state = states.borrow().clone();
                if matches!(state.phase, Phase::Connected | Phase::Failed) {
                    return Ok::<_, AnyhowError>(state);
                }
                states.changed().await?;
            }
        })
        .await??;
        if started.phase != Phase::Connected {
            return Err(anyhow!(
                "report channel failed before health loss: {started:?}"
            ));
        }
        if ingress
            .accepted
            .lock()
            .map_err(|_| anyhow!("baselines poisoned"))?
            .len()
            != 2
        {
            return Err(anyhow!(
                "report channel became Connected without both baselines"
            ));
        }
        block.store(true, Ordering::Release);
        timeout(Duration::from_secs(5), async {
            loop {
                let state = states.borrow().clone();
                if state.phase == Phase::Failed {
                    return Ok::<_, AnyhowError>(state);
                }
                states.changed().await?;
            }
        })
        .await?
    }
    .await;
    task.stop().await?;
    proxy.abort();
    let outcome = proxy.await;
    if let Ok(Err(cause)) = outcome {
        return Err(cause);
    }
    let failed = observed?;
    assert!(failed.last_failure.as_ref().is_some_and(|report| {
        report.kind == FailureKind::Retryable && report.summary.contains("RCB health Read")
    }));
    assert!(supervisor.load_handle().is_none());
    assert!(forwarded.load(Ordering::Acquire) >= 1);
    assert!(dropped.load(Ordering::Acquire) >= 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a separate fixed-commit peer for report startup readiness"]
async fn reference_peer_report_supervisor_connects_only_after_all_host_gi_receipts(
) -> AnyhowResult<()> {
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    let buffered_policy =
        buffered_reservation(&edition).context("unsupported report readiness peer edition")?;
    let address: SocketAddr = env::var("NG_IEC61850_READY_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("report readiness peer must use loopback"));
    }
    let (context, ingress) = two_source_report_context(address.port(), buffered_policy)?;
    let (supervisor, task, handle) = ready(context).await?;
    assert_eq!(
        supervisor.subscribe_state().borrow().phase,
        Phase::Connected
    );
    assert_eq!(
        ingress
            .accepted
            .lock()
            .map_err(|_| anyhow!("baselines poisoned"))?
            .len(),
        2
    );
    task.stop().await?;
    assert!(supervisor.load_handle().is_none());
    assert!(handle.live.load().is_none());
    Ok(())
}

#[tokio::test]
#[ignore = "requires a separate fixed-commit peer for failed report startup"]
async fn reference_peer_rejected_second_gi_never_publishes_connected() -> AnyhowResult<()> {
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    let buffered_policy =
        buffered_reservation(&edition).context("unsupported rejected-GI peer edition")?;
    let address: SocketAddr = env::var("NG_IEC61850_REJECT_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("rejected-GI peer must use loopback"));
    }
    let (context, ingress) = two_source_report_context(address.port(), buffered_policy)?;
    ingress
        .reject_after_first_baseline
        .store(true, Ordering::Release);
    let connector = MmsConnector::new(context).await?;
    let params = SupervisorParams {
        retry_policy: RetryPolicy::no_retry(),
        ..SupervisorParams::default()
    };
    let (supervisor, mut states) = SupervisorLoop::new_noop(
        connector,
        params,
        Some(Arc::clone(&ingress) as Arc<dyn SampleIngress>),
    );
    let supervisor = Arc::new(supervisor);
    let task = Arc::clone(&supervisor).start();
    let observed = timeout(Duration::from_secs(8), async {
        let mut connected = false;
        loop {
            let state = states.borrow().clone();
            connected |= state.phase == Phase::Connected;
            if state.phase == Phase::Failed {
                return Ok::<bool, AnyhowError>(connected);
            }
            states.changed().await?;
        }
    })
    .await;
    let last_state = states.borrow().clone();
    task.stop().await?;
    assert!(!observed
        .with_context(|| format!("startup failure was not observed: {last_state:?}"))??);
    assert!(supervisor.load_handle().is_none());
    assert_eq!(
        ingress
            .accepted
            .lock()
            .map_err(|_| anyhow!("baselines poisoned"))?
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires a separate fixed-commit peer for the aggregate startup deadline"]
async fn reference_peer_report_startup_deadline_joins_without_connected() -> AnyhowResult<()> {
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    let buffered_policy =
        buffered_reservation(&edition).context("unsupported startup-deadline peer edition")?;
    let address: SocketAddr = env::var("NG_IEC61850_TIMEOUT_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("startup-deadline peer must use loopback"));
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_port = listener.local_addr()?.port();
    let delayed_requests = Arc::new(AtomicUsize::new(0));
    let proxy_delayed_requests = Arc::clone(&delayed_requests);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(address).await?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let upstream = async {
            loop {
                let frame = match read_tpkt(&mut client_reader).await {
                    Ok(frame) => frame,
                    Err(cause)
                        if cause.downcast_ref::<IoError>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
                            )
                        }) =>
                    {
                        break;
                    }
                    Err(cause) => return Err(cause),
                };
                if frame
                    .windows(b"$RptEna".len())
                    .any(|part| part == b"$RptEna")
                {
                    proxy_delayed_requests.fetch_add(1, Ordering::AcqRel);
                    time::sleep(Duration::from_secs(6)).await;
                }
                if let Err(cause) = server_writer.write_all(&frame).await {
                    if matches!(
                        cause.kind(),
                        StdErrorKind::BrokenPipe | StdErrorKind::ConnectionReset
                    ) {
                        break;
                    }
                    return Err(cause.into());
                }
            }
            Ok::<(), AnyhowError>(())
        };
        let downstream = async {
            loop {
                let frame = match read_tpkt(&mut server_reader).await {
                    Ok(frame) => frame,
                    Err(cause)
                        if cause.downcast_ref::<IoError>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
                            )
                        }) =>
                    {
                        break;
                    }
                    Err(cause) => return Err(cause),
                };
                if let Err(cause) = client_writer.write_all(&frame).await {
                    if matches!(
                        cause.kind(),
                        StdErrorKind::BrokenPipe | StdErrorKind::ConnectionReset
                    ) {
                        break;
                    }
                    return Err(cause.into());
                }
            }
            Ok::<(), AnyhowError>(())
        };
        tokio::try_join!(upstream, downstream)?;
        Ok::<(), AnyhowError>(())
    });
    let (mut context, ingress) = two_source_report_context(proxy_port, buffered_policy)?;
    let previous = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    let mut config = previous.config.clone();
    config.limits.report_startup_timeout_ms = 5_000;
    context.runtime_channel = Arc::new(MmsChannel {
        id: previous.id,
        name: previous.name.clone(),
        driver_id: previous.driver_id,
        collection_type: previous.collection_type,
        report_type: previous.report_type,
        period: previous.period,
        status: previous.status,
        connection_policy: previous.connection_policy.clone(),
        config,
    });
    let connector = MmsConnector::new(context).await?;
    let params = SupervisorParams {
        retry_policy: RetryPolicy::no_retry(),
        ..SupervisorParams::default()
    };
    let (supervisor, mut states) = SupervisorLoop::new_noop(
        connector,
        params,
        Some(Arc::clone(&ingress) as Arc<dyn SampleIngress>),
    );
    let supervisor = Arc::new(supervisor);
    let task = Arc::clone(&supervisor).start();
    let observed = timeout(Duration::from_secs(12), async {
        let mut connected = false;
        loop {
            let state = states.borrow().clone();
            connected |= state.phase == Phase::Connected;
            if state.phase == Phase::Failed {
                return Ok::<bool, AnyhowError>(connected);
            }
            states.changed().await?;
        }
    })
    .await;
    let last_state = states.borrow().clone();
    task.stop().await?;
    proxy.abort();
    let result = proxy.await;
    if let Ok(Err(cause)) = result {
        return Err(cause);
    }
    assert!(delayed_requests.load(Ordering::Acquire) >= 1);
    assert!(!observed
        .with_context(|| format!("startup deadline was not observed: {last_state:?}"))??);
    assert!(supervisor.load_handle().is_none());
    Ok(())
}

#[tokio::test]
#[ignore = "requires concurrent fixed-commit external Ed1/Ed2/Ed2.1 reporting peers"]
async fn reference_peer_mixed_editions_report_preflight_is_isolated() -> AnyhowResult<()> {
    let ports = [
        "NG_IEC61850_PREFLIGHT_PEER_ED1_ADDR",
        "NG_IEC61850_PREFLIGHT_PEER_ED2_ADDR",
        "NG_IEC61850_PREFLIGHT_PEER_ED21_ADDR",
    ]
    .map(|key| -> AnyhowResult<u16> {
        let address: SocketAddr = env::var(key)?.parse()?;
        if !address.ip().is_loopback() {
            return Err(anyhow!("mixed report preflight peer must use loopback"));
        }
        Ok(address.port())
    })
    .into_iter()
    .collect::<AnyhowResult<Vec<_>>>()?;
    let (ed1, ed2, ed21) = tokio::join!(
        report_source_preflight(
            ports[0],
            ReportKind::Buffered,
            ReservationPolicy::BrImplicitNoReservationField,
        ),
        report_source_preflight(
            ports[1],
            ReportKind::Buffered,
            ReservationPolicy::BrTimed { seconds: 60 },
        ),
        report_source_preflight(
            ports[2],
            ReportKind::Buffered,
            ReservationPolicy::BrTimed { seconds: 60 },
        ),
    );
    ed1??;
    ed2??;
    ed21??;
    let (ed1, ed2, ed21) = tokio::join!(
        report_source_preflight(
            ports[0],
            ReportKind::Buffered,
            ReservationPolicy::BrTimed { seconds: 60 }
        ),
        report_source_preflight(
            ports[1],
            ReportKind::Unbuffered,
            ReservationPolicy::UrUnreserved
        ),
        report_source_preflight(
            ports[2],
            ReportKind::Unbuffered,
            ReservationPolicy::UrUnreserved
        ),
    );
    assert!(matches!(ed1?, Err(DriverError::ConfigurationError(_))));
    ed2??;
    ed21??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires all three fixed-commit external Edition peers via cargo xtask verify fixtures --suite iec61850"]
async fn reference_peer_mixed_editions_have_independent_live_associations() -> AnyhowResult<()> {
    let addresses = [
        env::var("NG_IEC61850_PEER_ED1_ADDR")?,
        env::var("NG_IEC61850_PEER_ED2_ADDR")?,
        env::var("NG_IEC61850_PEER_ED21_ADDR")?,
    ];
    let ports = addresses
        .iter()
        .map(|address| -> AnyhowResult<u16> {
            let address: SocketAddr = address.parse()?;
            if !address.ip().is_loopback() {
                return Err(anyhow!("mixed-edition test peer must use loopback"));
            }
            Ok(address.port())
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    let (first, second, third) = tokio::join!(
        poll_independent_edition(ports[0]),
        poll_independent_edition(ports[1]),
        poll_independent_edition(ports[2]),
    );
    first?;
    second?;
    third?;
    Ok(())
}

async fn mixed_edition_report_stream(
    port: u16,
    reservation: ReservationPolicy,
) -> AnyhowResult<()> {
    let (handle, ingress) = report_handle(port, ReportKind::Buffered, reservation)?;
    let (mut link, deadline) = report_link(port, &handle).await?;
    let cancel = CancellationToken::new();
    let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
    let mut writer = link.activate()?;
    let (ready_sender, ready_receiver) = oneshot::channel();
    let mut readiness = Some(ready_sender);
    let mut controls = closed_control_queue();
    let mut running = Box::pin(session::run_reporting(
        &mut link,
        &mut writer,
        &mut verified,
        &handle,
        &mut controls,
        ReportOwnerEpoch {
            generation: GENERATION,
            cancel: &cancel,
        },
        &mut readiness,
    ));
    let observed = async {
        ready_receiver.await??;
        loop {
            let complete = {
                let baseline = ingress
                    .accepted
                    .lock()
                    .map_err(|_| anyhow!("baseline poisoned"))?;
                let patches = ingress
                    .patches
                    .lock()
                    .map_err(|_| anyhow!("patches poisoned"))?;
                baseline.len() == 1 && patches.iter().any(|patch| patch.point_id == 3)
            };
            if complete {
                return Ok::<(), AnyhowError>(());
            }
            ingress.changed.notified().await;
        }
    };
    tokio::select! {
        outcome = &mut running => return Err(anyhow!("mixed-edition report owner stopped before its own change: {outcome:?}")),
        result = timeout(Duration::from_secs(8), observed) => result??,
    }
    cancel.cancel();
    running.await?;
    drop(writer);
    drop(link);
    Ok(())
}

#[tokio::test]
#[ignore = "requires three concurrent fixed-commit Edition peers with independent live report streams"]
async fn reference_peer_mixed_editions_have_independent_live_report_streams() -> AnyhowResult<()> {
    let addresses = [
        env::var("NG_IEC61850_MIXED_REPORT_PEER_ED1_ADDR")?,
        env::var("NG_IEC61850_MIXED_REPORT_PEER_ED2_ADDR")?,
        env::var("NG_IEC61850_MIXED_REPORT_PEER_ED21_ADDR")?,
    ];
    let ports = addresses
        .iter()
        .map(|address| -> AnyhowResult<u16> {
            let address: SocketAddr = address.parse()?;
            if !address.ip().is_loopback() {
                return Err(anyhow!("mixed-edition report peer must use loopback"));
            }
            Ok(address.port())
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    let (first, second, third) = tokio::join!(
        mixed_edition_report_stream(ports[0], ReservationPolicy::BrImplicitNoReservationField),
        mixed_edition_report_stream(ports[1], ReservationPolicy::BrTimed { seconds: 60 }),
        mixed_edition_report_stream(ports[2], ReservationPolicy::BrTimed { seconds: 60 }),
    );
    first?;
    second?;
    third?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires external pinned libIEC61850 TCP fixture"]
async fn reference_peer_association_discovery_types_poll_aliases_and_join() -> AnyhowResult<()> {
    let (ctx, items, ingress) = fixture(
        peer()?.port(),
        vec![
            point(3, DataType::Binary, true)?,
            point(4, DataType::Binary, false)?,
        ],
    )?;
    let (supervisor, task, handle) = ready(ctx).await?;
    assert_eq!(handle.collector_concurrency_profile().get(), 4);
    let result = collect_compiled(&handle, &items, collection_context(&items)?).await;
    task.stop().await?;
    let outcome = result?;
    let data = outcome.data();
    assert!(supervisor.load_handle().is_none());
    assert!(handle.live.load().is_none());
    assert_eq!(data.len(), 1);
    let values = samples(&data[0]);
    assert_eq!(values.len(), 2);
    let explicit = values
        .iter()
        .find(|value| value.point_id == 3)
        .context("explicit point")?;
    let implicit = values
        .iter()
        .find(|value| value.point_id == 4)
        .context("implicit point")?;
    assert_eq!(explicit.source_quality.validity, QualityValidity::Good);
    assert!(explicit.source_time.is_some());
    assert_eq!(implicit.source_quality.validity, QualityValidity::Unknown);
    assert_eq!(implicit.source_time, None);
    assert_eq!(
        implicit.origin.session_epoch.map(SessionEpoch::get),
        Some(9)
    );
    assert!(ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("poisoned"))?
        .is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 parameter server"]
async fn reference_peer_combined_parameter_one_business_point_controls_only_the_declared_writer(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_PARAMETER_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("non-local parameter peer"));
    }
    let configuration = PointConfig::ReadWrite {
        read: parameter_read_point()?.config.clone(),
        write: ParameterWritePointConfig {
            object_reference: "SampleIEDDevice1/LLN0.Setpoint.setVal".into(),
            functional_constraint: "SP".into(),
        },
    };
    let point = Iec61850Converter.convert_runtime_point(PointModel {
        id: 30,
        device_id: 2,
        name: "Setpoint".into(),
        key: "setpoint".into(),
        r#type: DataPointType::Telemetry,
        data_type: DataType::Int32,
        access_mode: AccessMode::ReadWrite,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        driver_config: serde_json::to_value(configuration)?,
    })?;
    let reader = Arc::clone(&point)
        .downcast_arc::<Point>()
        .map_err(|_| anyhow!("missing read target"))?;
    let (mut context, items, _) = fixture(address.port(), vec![reader])?;
    let device = Arc::clone(context.devices.first().context("logical device")?);
    context
        .points_by_device
        .get_mut(&2)
        .context("catalog")?
        .push(parameter_write_point()?);
    assert!(
        MmsCatalog::new(
            &context,
            context
                .runtime_channel
                .downcast_ref::<MmsChannel>()
                .context("MMS channel")?
        )
        .is_err(),
        "a second writer alias cannot acquire this FCDA"
    );
    context
        .points_by_device
        .get_mut(&2)
        .context("catalog")?
        .truncate(1);
    let (_, task, handle) = ready(context).await?;
    let result = async {
        let association = handle.live.load_full().context("live")?;
        for (value, denied, expected) in [(51, false, 51), (98, true, 51), (-31, false, -31)] {
            let progress = Arc::new(ParameterProgress::default());
            progress.deny.store(denied, Ordering::Release);
            let value = NGValue::Int32(value);
            let authority =
                parameter_context(&handle, &device, &point, &value, Arc::clone(&progress))?;
            let outcome = handle
                .write_point(Arc::clone(&device), Arc::clone(&point), &value, authority)
                .await;
            if denied {
                assert!(outcome.is_err());
            } else {
                assert!(matches!(outcome?, ControlOutcome::ServiceAccepted { .. }));
            }
            assert_eq!(
                progress.grants.load(Ordering::Acquire),
                usize::from(!denied)
            );
            let batch = collect_compiled(&handle, &items, collection_context(&items)?).await?;
            let batch = samples(&batch.data()[0]);
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].point_id, point.id());
            assert_eq!(batch[0].value, Some(NGValue::Int32(expected)));
            assert!(handle
                .live
                .load()
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, &association)));
        }
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 parameter server"]
async fn reference_peer_parameter_write_uses_durable_grant_and_same_poll_association(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_PARAMETER_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("parameter peer must be loopback"));
    }
    let (mut context, items, _) = fixture(address.port(), vec![parameter_read_point()?])?;
    let device = Arc::clone(context.devices.first().context("IEC parameter device")?);
    let writable = parameter_write_point()?;
    context
        .points_by_device
        .get_mut(&device.id())
        .context("IEC parameter device catalog")?
        .push(Arc::clone(&writable));
    let (_, task, handle) = ready(context).await?;
    let result = async {
        let value = NGValue::Int32(42);
        let progress = Arc::new(ParameterProgress::default());
        let authority =
            parameter_context(&handle, &device, &writable, &value, Arc::clone(&progress))?;
        let outcome = handle
            .write_point(
                Arc::clone(&device),
                Arc::clone(&writable),
                &value,
                authority,
            )
            .await?;
        assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
        assert_eq!(progress.grants.load(Ordering::Acquire), 1);
        let observed = collect_compiled(&handle, &items, collection_context(&items)?).await?;
        let first_samples = samples(&observed.data()[0]);
        assert_eq!(first_samples[0].value, Some(NGValue::Int32(42)));

        let denied = Arc::new(ParameterProgress::default());
        denied.deny.store(true, Ordering::Release);
        let refused = NGValue::Int32(99);
        let authority =
            parameter_context(&handle, &device, &writable, &refused, Arc::clone(&denied))?;
        assert!(handle
            .write_point(
                Arc::clone(&device),
                Arc::clone(&writable),
                &refused,
                authority
            )
            .await
            .is_err());
        assert_eq!(denied.grants.load(Ordering::Acquire), 0);
        let observed = collect_compiled(&handle, &items, collection_context(&items)?).await?;
        let second_samples = samples(&observed.data()[0]);
        assert_eq!(second_samples[0].value, Some(NGValue::Int32(42)));
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 report and parameter server"]
async fn reference_peer_parameter_write_keeps_report_owner_and_host_ingress_live(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_PARAMETER_REPORT_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("parameter report peer must be loopback"));
    }
    let (mut context, ingress) = report_context(
        address.port(),
        ReportKind::Unbuffered,
        ReservationPolicy::UrUnreserved,
    )?;
    let device = Arc::clone(context.devices.first().context("IEC report device")?);
    let writable = parameter_write_point()?;
    context
        .points_by_device
        .get_mut(&device.id())
        .context("IEC report parameter catalog")?
        .push(Arc::clone(&writable));
    let (_, task, handle) = ready(context).await?;
    let result = async {
        let value = NGValue::Int32(77);
        let progress = Arc::new(ParameterProgress::default());
        let authority =
            parameter_context(&handle, &device, &writable, &value, Arc::clone(&progress))?;
        let outcome = handle
            .write_point(
                Arc::clone(&device),
                Arc::clone(&writable),
                &value,
                authority,
            )
            .await?;
        assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
        assert_eq!(progress.grants.load(Ordering::Acquire), 1);
        timeout(Duration::from_secs(3), async {
            loop {
                if !ingress
                    .patches
                    .lock()
                    .map_err(|_| anyhow!("patches poisoned"))?
                    .is_empty()
                {
                    return Ok::<(), AnyhowError>(());
                }
                ingress.changed.notified().await;
            }
        })
        .await??;
        assert!(handle.live.load().is_some());

        let (mut observer, _) = report_link(address.port(), &handle).await?;
        let request = Request::Read {
            specification_with_result: false,
            access: VariableAccess::Explicit(
                vec![ObjectName::Domain {
                    domain: Cow::Borrowed("SampleIEDDevice1"),
                    item: Cow::Borrowed("LLN0$SP$Setpoint$setVal"),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
        };
        let cancel = CancellationToken::new();
        let ticket = observer
            .submit(&request, Instant::now() + Duration::from_secs(3), &cancel)
            .await?;
        let mut payload = timeout(Duration::from_secs(3), observer.receive_payload()).await??;
        let (raw, outcome) = observer.classify(&mut payload)?;
        assert!(matches!(
            outcome,
            ReceiveOutcome::Matched { ticket: actual, .. } if actual == ticket
        ));
        let Pdu::Response {
            service: Response::Read { results, .. },
            ..
        } = mms::decode(&raw, observer.codec_limits(), &mut association::budget()?)?
        else {
            return Err(anyhow!("parameter observer did not receive MMS Read"));
        };
        assert!(matches!(
            results.as_slice(),
            [AccessResult::Success(Data::Integer(77))]
        ));
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    result
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 parameter server"]
async fn reference_peer_parameter_write_disconnect_after_send_is_unknown() -> AnyhowResult<()> {
    let target: SocketAddr = env::var("NG_IEC61850_PARAMETER_PEER_ADDR")?.parse()?;
    if !target.ip().is_loopback() {
        return Err(anyhow!("parameter peer must be loopback"));
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let drop_next = Arc::new(AtomicBool::new(false));
    let forwarded = Arc::new(Notify::new());
    let proxy_drop = Arc::clone(&drop_next);
    let proxy_forwarded = Arc::clone(&forwarded);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(target).await?;
        let (mut client_read, mut client_write) = client.into_split();
        let (mut server_read, mut server_write) = server.into_split();
        let forward = async {
            let mut buffer = [0; 8192];
            loop {
                let count = client_read.read(&mut buffer).await?;
                if count == 0 {
                    return Ok::<(), IoError>(());
                }
                server_write.write_all(&buffer[..count]).await?;
                if proxy_drop.load(Ordering::Acquire) {
                    proxy_forwarded.notify_one();
                    return Ok(());
                }
            }
        };
        let backward = async {
            io::copy(&mut server_read, &mut client_write)
                .await
                .map(|_| ())
        };
        tokio::select! { result = forward => result, result = backward => result }
    });
    let (mut context, _, _) = fixture(port, vec![parameter_read_point()?])?;
    let device = Arc::clone(context.devices.first().context("IEC parameter device")?);
    let writable = parameter_write_point()?;
    context
        .points_by_device
        .get_mut(&device.id())
        .context("IEC parameter catalog")?
        .push(Arc::clone(&writable));
    let (_, task, handle) = ready(context).await?;
    drop_next.store(true, Ordering::Release);
    let value = NGValue::Int32(51);
    let progress = Arc::new(ParameterProgress::default());
    let authority = parameter_context(&handle, &device, &writable, &value, Arc::clone(&progress))?;
    let outcome = handle
        .write_point(
            Arc::clone(&device),
            Arc::clone(&writable),
            &value,
            authority,
        )
        .await;
    timeout(Duration::from_secs(2), forwarded.notified()).await?;
    timeout(Duration::from_secs(2), proxy).await???;
    task.stop().await?;
    assert_eq!(progress.grants.load(Ordering::Acquire), 1);
    assert!(matches!(
        outcome,
        Ok(ControlOutcome::SentWithoutConfirmation { .. })
    ));
    Ok(())
}
#[tokio::test]
#[ignore = "requires external pinned libIEC61850 TCP fixture"]
async fn reference_peer_dropped_poll_closes_exact_tcp_owner_without_bypassing_host(
) -> AnyhowResult<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let target = peer()?;
    let blocked = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(Notify::new());
    let proxy_blocked = Arc::clone(&blocked);
    let proxy_seen = Arc::clone(&seen);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(target).await?;
        let (mut cr, mut cw) = client.into_split();
        let (mut sr, mut sw) = server.into_split();
        let forward = async { io::copy(&mut cr, &mut sw).await.map(|_| ()) };
        let backward = async {
            let mut buffer = [0; 8192];
            loop {
                let count = sr.read(&mut buffer).await?;
                if count == 0 {
                    return Ok::<(), IoError>(());
                }
                if proxy_blocked.load(Ordering::Acquire) {
                    proxy_seen.notify_one();
                    future::pending::<()>().await;
                }
                cw.write_all(&buffer[..count]).await?;
            }
        };
        tokio::select! {result=forward=>result,result=backward=>result}
    });
    let (ctx, items, ingress) = fixture(port, vec![point(3, DataType::Binary, false)?])?;
    let (_, task, handle) = ready(ctx).await?;
    blocked.store(true, Ordering::Release);
    let read_handle = Arc::clone(&handle);
    let poll = tokio::spawn(async move {
        collect_compiled(&read_handle, &items, collection_context(&items)?).await
    });
    timeout(Duration::from_secs(2), seen.notified()).await?;
    poll.abort();
    assert!(poll.await.is_err());
    timeout(Duration::from_secs(2), async {
        while handle.live.load().is_some() {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    timeout(Duration::from_secs(2), proxy).await???;
    task.stop().await?;
    let accepted = ingress.accepted.lock().map_err(|_| anyhow!("poisoned"))?;
    assert!(
        accepted.is_empty(),
        "cancelled driver calls cannot bypass the host attempt owner"
    );
    assert!(handle.live.load().is_none());
    Ok(())
}

#[tokio::test]
async fn queued_deadline_revokes_native_job_before_it_is_dequeued() -> AnyhowResult<()> {
    let (ctx, items, ingress) = fixture(102, vec![point(3, DataType::Binary, false)?])?;
    let channel = Arc::clone(&ctx.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    // Build a distinct typed channel with a short operational read deadline.
    let configured = channel.as_ref();
    let short = Arc::new(MmsChannel {
        id: configured.id,
        name: configured.name.clone(),
        driver_id: configured.driver_id,
        collection_type: configured.collection_type,
        report_type: configured.report_type,
        period: configured.period,
        status: configured.status,
        connection_policy: ConnectionPolicy {
            read_timeout_ms: 10,
            ..configured.connection_policy.clone()
        },
        config: configured.config.clone(),
    });
    let catalog = Arc::new(MmsCatalog::new(&ctx, &short)?);
    let handle = MmsHandle::new(
        short,
        catalog,
        Arc::clone(&ingress) as Arc<dyn SampleIngress>,
        ctx.pending_ingress.clone(),
    );
    let (tx, mut rx) = mpsc::channel(1);
    let quota = Arc::new(Semaphore::new(1));
    handle.live.store(Some(Arc::new(Live {
        generation: GENERATION,
        calling_window: 1,
        send_bound: 65536,
        receive_bound: 65536,
        tx,
        control_tx: mpsc::channel(1).0,
        controls: Arc::new(BTreeMap::new()),
        control_bytes: Arc::new(Semaphore::new(1024)),
        control_count: Arc::new(Semaphore::new(1)),
        cancel: CancellationToken::new(),
        quota: Arc::clone(&quota),
        result_bytes: Arc::new(Semaphore::new(4096)),
    })));
    assert!(matches!(
        collect_compiled(&handle, &items, collection_context(&items)?).await,
        Err(DriverError::Timeout(_))
    ));
    assert_eq!(
        ingress
            .accepted
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .len(),
        0
    );
    let job = rx.try_recv()?;
    assert!(job.context.cancellation().is_cancelled());
    assert!(Instant::now() >= job.deadline);
    assert_eq!(quota.available_permits(), 0);
    drop(job);
    assert_eq!(quota.available_permits(), 1);
    assert_eq!(
        ingress
            .accepted
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .len(),
        0
    );
    // Only the host attempt owner records freshness; dropping native jobs releases quotas.
    Ok(())
}

#[tokio::test]
#[ignore = "requires external pinned libIEC61850 TCP fixture"]
async fn reference_peer_per_variable_denial_preserves_other_observations() -> AnyhowResult<()> {
    let mut denied =
        Arc::try_unwrap(point(4, DataType::Binary, false)?).map_err(|_| anyhow!("point shared"))?;
    denied.config.object_reference = "SampleIEDDevice1/MMXU1.Mod".into();
    denied.root = denied.config.validate()?;
    denied.source_id = denied.config.source_id(&denied.root)?;
    let (ctx, items, _) = fixture(
        peer()?.port(),
        vec![point(3, DataType::Binary, false)?, Arc::new(denied)],
    )?;
    let (_, task, handle) = ready(ctx).await?;
    let result = collect_compiled(&handle, &items, collection_context(&items)?).await;
    task.stop().await?;
    let outcome = result?;
    let data = outcome.data();
    let values = samples(&data[0]);
    let current = values
        .iter()
        .find(|sample| sample.point_id == 3)
        .context("successful point")?;
    let stale = values
        .iter()
        .find(|sample| sample.point_id == 4)
        .context("denied point")?;
    assert_eq!(current.update_kind, SampleUpdateKind::Observation);
    assert!(current.value.is_some());
    assert_eq!(stale.update_kind, SampleUpdateKind::Freshness);
    assert_eq!(stale.freshness, Freshness::Stale);
    assert_eq!(stale.value, None);
    Ok(())
}

#[tokio::test]
async fn failed_initialization_owns_and_closes_its_partial_tcp_connection() -> AnyhowResult<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let mut bytes = [0; 256];
        let count = stream.read(&mut bytes).await?;
        if count == 0 {
            return Err(IoError::other("missing COTP connection request"));
        }
        let count = timeout(Duration::from_secs(2), stream.read(&mut bytes))
            .await
            .map_err(IoError::other)??;
        Ok::<usize, IoError>(count)
    });
    let (mut ctx, _, _) = fixture(port, vec![point(3, DataType::Binary, false)?])?;
    let old = Arc::clone(&ctx.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    ctx.runtime_channel = Arc::new(MmsChannel {
        id: old.id,
        name: old.name.clone(),
        driver_id: old.driver_id,
        collection_type: old.collection_type,
        report_type: old.report_type,
        period: old.period,
        status: old.status,
        connection_policy: ConnectionPolicy {
            connect_timeout_ms: 100,
            ..old.connection_policy.clone()
        },
        config: old.config.clone(),
    });
    let connector = MmsConnector::new(ctx).await?;
    let (supervisor, mut states) =
        SupervisorLoop::new_noop(connector, SupervisorParams::default(), None);
    let supervisor = Arc::new(supervisor);
    let task = Arc::clone(&supervisor).start();
    let result = timeout(Duration::from_secs(2), async {
        loop {
            let state = states.borrow().clone();
            assert_ne!(state.phase, Phase::Connected);
            if state.phase == Phase::Reconnecting || state.phase == Phase::Failed {
                return Ok::<(), AnyhowError>(());
            }
            states.changed().await?;
        }
    })
    .await;
    task.stop().await?;
    result??;
    assert_eq!(timeout(Duration::from_secs(2), peer).await???, 0);
    assert!(supervisor.load_handle().is_none());
    Ok(())
}

#[tokio::test]
#[ignore = "requires external pinned libIEC61850 TCP fixture"]
async fn reference_peer_mismatched_declared_type_never_publishes_ready() -> AnyhowResult<()> {
    let (ctx, _, ingress) = fixture(peer()?.port(), vec![point(3, DataType::Int32, false)?])?;
    let connector = MmsConnector::new(ctx).await?;
    let (supervisor, mut states) =
        SupervisorLoop::new_noop(connector, SupervisorParams::default(), Some(ingress));
    let supervisor = Arc::new(supervisor);
    let task = Arc::clone(&supervisor).start();
    let result = timeout(Duration::from_secs(3), async {
        loop {
            let state = states.borrow().clone();
            assert_ne!(state.phase, Phase::Connected);
            if state.phase == Phase::Failed {
                return Ok::<(), AnyhowError>(());
            }
            states.changed().await?;
        }
    })
    .await;
    task.stop().await?;
    result??;
    assert!(supervisor.load_handle().is_none());
    Ok(())
}

#[tokio::test]
#[ignore = "requires external pinned libIEC61850 TCP fixture"]
async fn reference_peer_output_budget_stays_owned_until_host_disposition() -> AnyhowResult<()> {
    let (ctx, items, ingress) = fixture(peer()?.port(), vec![point(3, DataType::Binary, false)?])?;
    let (_, task, handle) = ready(ctx).await?;
    let live = handle.live.load_full().context("live")?;
    let permits = u32::try_from(live.result_bytes.available_permits())?;
    let held = Arc::clone(&live.result_bytes).try_acquire_many_owned(permits)?;
    let result = collect_compiled(&handle, &items, collection_context(&items)?).await;
    assert!(matches!(result, Err(DriverError::SessionError(_))));
    assert_eq!(
        ingress
            .accepted
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .len(),
        0
    );
    drop(held);
    let result = collect_compiled(&handle, &items, collection_context(&items)?).await;
    task.stop().await?;
    assert!(result.is_ok());
    assert!(live.result_bytes.available_permits() < usize::try_from(permits)?);
    drop(result);
    assert_eq!(
        live.result_bytes.available_permits(),
        usize::try_from(permits)?
    );
    Ok(())
}

#[test]
fn variable_quality_keeps_missing_validity_unknown_and_string_sizes_do_not_widen(
) -> AnyhowResult<()> {
    let shape = Shape::Structure(vec![
        (Some(Arc::from("q")), Shape::Bits(-13)),
        (Some(Arc::from("t")), Shape::Utc),
    ]);
    let point = point(3, DataType::Binary, true)?;
    let mapping = Mapping::new(&shape, &point)?;
    for (unused, payload, expected) in [
        (6, 0x00, QualityValidity::Good),
        (6, 0x40, QualityValidity::Invalid),
        (6, 0x80, QualityValidity::Unknown),
        (6, 0xc0, QualityValidity::Questionable),
        (7, 0x00, QualityValidity::Unknown),
    ] {
        let bytes = [payload];
        let value = Data::Structure(vec![
            Data::BitString(BitString::new(unused, &bytes)?.into()),
            Data::UtcTime([0; 8]),
        ]);
        shape.validate(&value)?;
        let sample = mapping.sample(
            &point,
            &value,
            Utc::now(),
            GENERATION,
            Arc::clone(&point.key),
        )?;
        assert_eq!(sample.source_quality.validity, expected);
        assert_eq!(
            sample.source_quality.raw.context("raw q")?.bit_len,
            u16::from(8 - unused)
        );
    }
    Shape::Utf8(2).validate(&Data::MmsString(Cow::Borrowed("电流")))?;
    assert!(matches!(
        Shape::Utf8(-1).validate(&Data::MmsString(Cow::Borrowed("电流"))),
        Err(ProtocolError::InvalidSchema { .. })
    ));
    Shape::Octets(0).validate(&Data::OctetString(Cow::Borrowed(&[])))?;
    assert!(matches!(
        Shape::Octets(0).validate(&Data::OctetString(Cow::Borrowed(&[1]))),
        Err(ProtocolError::InvalidSchema { .. })
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires external pinned libIEC61850 directory-filtered TCP fixture"]
async fn reference_peer_hidden_directory_does_not_override_exact_attribute_evidence(
) -> AnyhowResult<()> {
    let address = env::var("NG_IEC61850_HIDDEN_PEER_ADDR")?.parse::<SocketAddr>()?;
    assert!(address.ip().is_loopback());
    let (ctx, items, _) = fixture(address.port(), vec![point(3, DataType::Binary, false)?])?;
    let (_, task, handle) = ready(ctx).await?;
    let result = collect_compiled(&handle, &items, collection_context(&items)?).await;
    task.stop().await?;
    let outcome = result?;
    let data = outcome.data();
    assert_eq!(
        samples(&data[0])[0].update_kind,
        SampleUpdateKind::Observation
    );
    let mut absent =
        Arc::try_unwrap(point(3, DataType::Binary, false)?).map_err(|_| anyhow!("point shared"))?;
    absent.config.object_reference = "SampleIEDDevice1/LLN0.UnknownObject".into();
    absent.root = absent.config.validate()?;
    absent.source_id = absent.config.source_id(&absent.root)?;
    let (ctx, _, _) = fixture(address.port(), vec![Arc::new(absent)])?;
    match ready(ctx).await {
        Err(cause) => assert!(cause.to_string().contains("peer startup failed"), "{cause}"),
        Ok((_, task, _)) => {
            task.stop().await?;
            return Err(anyhow!("unknown exact object unexpectedly became ready"));
        }
    }
    Ok(())
}

#[test]
fn logical_device_configuration_is_required_without_empty_or_name_fallback() -> AnyhowResult<()> {
    for config in [
        None,
        Some(serde_json::json!({})),
        Some(serde_json::json!({"logicalDevice":""})),
        Some(serde_json::json!({"logicalDevice":"IED/LD"})),
    ] {
        let model = DeviceModel {
            id: 2,
            channel_id: 1,
            device_name: "SampleIEDDevice1".into(),
            device_type: "ied".into(),
            status: Status::Enabled,
            driver_config: config,
        };
        assert!(matches!(
            Iec61850Converter.convert_runtime_device(model),
            Err(DriverError::ConfigurationError(_))
        ));
    }
    let model = DeviceModel {
        id: 2,
        channel_id: 1,
        device_name: "unrelated display name".into(),
        device_type: "ied".into(),
        status: Status::Enabled,
        driver_config: Some(serde_json::json!({"logicalDevice":"SampleIEDDevice1"})),
    };
    let device = Iec61850Converter.convert_runtime_device(model)?;
    assert_eq!(
        device
            .downcast_ref::<Device>()
            .context("typed device")?
            .logical_device
            .as_ref(),
        "SampleIEDDevice1"
    );
    Ok(())
}

#[tokio::test]
async fn cross_domain_points_and_duplicate_device_bindings_fail_before_io() -> AnyhowResult<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    for status in [Status::Enabled, Status::Disabled] {
        let mut wrong = Arc::try_unwrap(point(3, DataType::Binary, false)?)
            .map_err(|_| anyhow!("point shared"))?;
        wrong.config.object_reference = "OtherIEDDevice1/LLN0.Mod".into();
        wrong.root = wrong.config.validate()?;
        wrong.source_id = wrong.config.source_id(&wrong.root)?;
        let (mut ctx, _, _) = fixture(port, vec![Arc::new(wrong)])?;
        ctx.devices = vec![Arc::new(Device {
            id: 2,
            channel_id: 1,
            name: "OtherIEDDevice1".into(),
            kind: "ied".into(),
            status,
            logical_device: Arc::from("SampleIEDDevice1"),
        })];
        assert!(matches!(
            MmsConnector::new(ctx).await,
            Err(DriverError::ConfigurationError(_))
        ));
    }
    for status in [Status::Enabled, Status::Disabled] {
        let (mut ctx, _, _) = fixture(port, vec![point(3, DataType::Binary, false)?])?;
        ctx.devices.push(Arc::new(Device {
            id: 4,
            channel_id: 1,
            name: "another display name".into(),
            kind: "ied".into(),
            status,
            logical_device: Arc::from("SampleIEDDevice1"),
        }));
        assert!(matches!(
            MmsConnector::new(ctx).await,
            Err(DriverError::ConfigurationError(_))
        ));
    }
    assert!(timeout(Duration::from_millis(20), listener.accept())
        .await
        .is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires external pinned libIEC61850 TCP fixture"]
async fn reference_peer_output_budget_includes_device_envelope_strings() -> AnyhowResult<()> {
    let (mut ctx, mut items, ingress) =
        fixture(peer()?.port(), vec![point(3, DataType::Binary, false)?])?;
    let device: Arc<dyn RuntimeDevice> = Arc::new(Device {
        id: 2,
        channel_id: 1,
        name: "d".repeat(16 * 1024),
        kind: "ied".into(),
        status: Status::Enabled,
        logical_device: Arc::from("SampleIEDDevice1"),
    });
    ctx.devices = vec![Arc::clone(&device)];
    items[0].0 = device;
    let (_, task, handle) = ready(ctx).await?;
    let live = handle.live.load_full().context("live")?;
    let available = live.result_bytes.available_permits();
    let held =
        Arc::clone(&live.result_bytes).try_acquire_many_owned(u32::try_from(available - 4096)?)?;
    let result = collect_compiled(&handle, &items, collection_context(&items)?).await;
    task.stop().await?;
    assert!(matches!(result, Err(DriverError::SessionError(_))));
    assert_eq!(
        ingress
            .accepted
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .len(),
        0
    );
    drop(held);
    assert_eq!(live.result_bytes.available_permits(), available);
    Ok(())
}

fn nested_type(writer: &mut Writer, levels: usize) -> GenericResult<(), ProtocolError> {
    if levels == 0 {
        return writer.integer_i128(Tag::new(Class::Context, false, 5), 8);
    }
    writer.constructed(
        Tag::new(Class::Context, true, 2),
        LengthForm::Definite,
        |writer| {
            writer.constructed(
                Tag::new(Class::Context, true, 1),
                LengthForm::Definite,
                |writer| {
                    writer.constructed(
                        Tag::new(Class::Universal, true, 16),
                        LengthForm::Definite,
                        |writer| {
                            writer.primitive(Tag::new(Class::Context, false, 0), b"member")?;
                            writer.constructed(
                                Tag::new(Class::Context, true, 1),
                                LengthForm::Definite,
                                |writer| nested_type(writer, levels - 1),
                            )
                        },
                    )
                },
            )
        },
    )
}
#[test]
fn declared_mms_nesting_accounts_for_attribute_schema_wrappers() -> AnyhowResult<()> {
    let mut writer = Writer::new(EncodeLimits {
        max_depth: 64,
        ..EncodeLimits::default()
    })?;
    writer.constructed(
        Tag::new(Class::Context, true, 1),
        LengthForm::Definite,
        |writer| {
            writer.integer_i128(Tag::new(Class::Universal, false, 2), 1)?;
            writer.constructed(
                Tag::new(Class::Context, true, 6),
                LengthForm::Definite,
                |writer| {
                    writer.boolean(Tag::new(Class::Context, false, 0), false)?;
                    writer.constructed(
                        Tag::new(Class::Context, true, 2),
                        LengthForm::Definite,
                        |writer| nested_type(writer, 10),
                    )
                },
            )
        },
    )?;
    let bytes = writer.finish()?;
    let limits = CodecLimits {
        data: DataLimits {
            max_depth: 12,
            ..DataLimits::default()
        },
        ..CodecLimits::default()
    };
    assert!(matches!(
        mms::decode(&bytes, limits, &mut DecodeBudget::new(Default::default())?),
        Err(ProtocolError::LimitExceeded { limit: 32, .. })
    ));
    let pdu = mms::decode(&bytes, limits, &mut association::budget()?)?;
    assert!(matches!(
        pdu,
        CodecPdu::Response {
            service: CodecResponse::GetVariableAccessAttributes {
                specification: TypeSpecification::Structure { .. },
                ..
            },
            ..
        }
    ));
    Ok(())
}

fn collection_context(items: &[CollectItem]) -> DriverResult<CollectionContext> {
    CollectionContext::new(
        CollectionIdentity {
            generation: GENERATION,
            attempt: 1,
        },
        CollectionPlan::from_items(items, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?,
        Instant::now() + Duration::from_secs(3),
        CancellationToken::new(),
    )
}

async fn collect_compiled(
    handle: &MmsHandle,
    items: &[CollectItem],
    context: CollectionContext,
) -> DriverResult<CollectionOutcome> {
    let caps = handle
        .session_capabilities()
        .unwrap_or_else(SessionCapabilities::static_default);
    let key = CollectionPlanCacheKey {
        activation_generation: ActivationGeneration::initial(),
        session_generation: SessionGeneration::initial(),
        capabilities: caps,
        concurrency_profile: 1,
    };
    let root = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let compiled = handle.compile_collection_plan(items, context.plan(), key, &budget)?;
    handle.execute_compiled_plan(&compiled, context).await
}

async fn read_tpkt<R: AsyncRead + Unpin>(reader: &mut R) -> AnyhowResult<Vec<u8>> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header).await?;
    if header[0] != 3 || header[1] != 0 {
        return Err(anyhow!("external peer sent an invalid TPKT header"));
    }
    let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
    if length < header.len() {
        return Err(anyhow!("external peer sent an invalid TPKT length"));
    }
    let mut frame = vec![0u8; length];
    frame[..header.len()].copy_from_slice(&header);
    reader.read_exact(&mut frame[header.len()..]).await?;
    Ok(frame)
}

struct ObservedReportSegment {
    sequence: u128,
    sub_sequence: Option<u16>,
    more: Option<bool>,
    segmented: bool,
    time_of_entry: Option<[u8; 6]>,
    entry_id: Option<Vec<u8>>,
    buffer_overflow: Option<bool>,
    general_interrogation: bool,
}

fn report_segment_in_tpkt(
    packet: &[u8],
    reassembly: &mut Reassembler,
    expected_report_id: &str,
) -> AnyhowResult<Option<ObservedReportSegment>> {
    let frame = Tpdu::decode(Bytes::copy_from_slice(
        packet.get(4..).ok_or_else(|| anyhow!("short TPKT"))?,
    ))?;
    let Tpdu::Data {
        end_of_tsdu,
        payload,
    } = frame
    else {
        return Ok(None);
    };
    let Some(tsdu) = reassembly.push(end_of_tsdu, payload)? else {
        return Ok(None);
    };
    let Spdu::Data(data) = session_wire::decode_tsdu(
        &tsdu,
        &mut SessionWireDecodeBudget::new(SessionWireLimits::default())?,
    )?
    else {
        return Ok(None);
    };
    let mut decode = association::budget()?;
    let Ppdu::Data(UserData::Fully(mut values)) = presentation_wire::decode(
        data,
        Service::Data { simple: false },
        PresentationWireLimits::default(),
        &mut decode,
    )?
    else {
        return Err(anyhow!("unexpected Presentation data in report stream"));
    };
    if values.len() != 1 || values[0].context_id != 3 {
        return Err(anyhow!("MMS report used another presentation context"));
    }
    let EmbeddedValue::SingleAsn1(value) = values.remove(0).value else {
        return Err(anyhow!("MMS report has no ASN.1 value"));
    };
    let end = value
        .offset
        .checked_add(value.encoded_len)
        .ok_or_else(|| anyhow!("MMS report source bounds overflow"))?;
    let raw = data
        .get(value.offset..end)
        .ok_or_else(|| anyhow!("MMS report source bounds invalid"))?;
    let Pdu::Unconfirmed(information) = mms::decode(raw, MmsLimits::default(), &mut decode)? else {
        return Ok(None);
    };
    let report = report::decode(information, 10, ReportLimits::default())?;
    if report.id != expected_report_id {
        return Err(anyhow!("unexpected report identity in segmented fixture"));
    }
    Ok(Some(ObservedReportSegment {
        sequence: report
            .sequence_number
            .ok_or_else(|| anyhow!("segmented fixture omitted SqNum"))?,
        sub_sequence: report.sub_sequence_number,
        more: report.more_segments_follow,
        segmented: report.options.segmentation,
        time_of_entry: report.time_of_entry,
        entry_id: report.entry_id.map(Cow::into_owned),
        buffer_overflow: report.buffer_overflow,
        general_interrogation: !report.members.is_empty()
            && report.members.iter().all(|member| {
                member
                    .reason
                    .as_ref()
                    .is_some_and(|reason| reason.general_interrogation)
            }),
    }))
}

async fn query_for_report_test<F>(
    link: &mut Link,
    request: &Request<'_>,
    deadline: Instant,
    cancel: &CancellationToken,
    limits: &Limits,
    mut on_report: F,
) -> DriverResult<Bytes>
where
    F: for<'a> FnMut(UnconfirmedFrame<'a>) -> DriverResult<()>,
{
    let ticket = link.submit(request, deadline, cancel).await?;
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(DriverError::ServiceUnavailable),
        _ = time::sleep_until(deadline.into()) => Err(association::error("report test deadline elapsed")),
        result = async {
            let mut events = 0usize;
            let mut bytes = 0usize;
            loop {
                let mut payload=link.receive_payload().await?;
                let (raw,outcome)=link.classify(&mut payload)?;
                match outcome {
                    ReceiveOutcome::Matched { ticket: actual, .. } if actual == ticket => return Ok(raw),
                    ReceiveOutcome::Unconfirmed(frame) => {
                        events = events.saturating_add(1);
                        bytes = bytes.saturating_add(raw.len());
                        if events > limits.max_interleaved_events || bytes > limits.max_interleaved_bytes {
                            return Err(association::error("interleaved MMS event budget exceeded"));
                        }
                        on_report(frame)?;
                    }
                    ReceiveOutcome::Late { .. } => {}
                    other => return Err(association::error(format!("unexpected report test event: {other:?}"))),
                }
            }
        } => result,
    };
    if result.is_err() {
        link.invalidate();
    }
    result
}

#[tokio::test]
#[ignore = "requires the fixed-commit external report peer via cargo xtask verify fixtures --suite iec61850"]
async fn reference_peer_report_before_enable_response_keeps_write_correlated() -> AnyhowResult<()> {
    let target: SocketAddr = env::var("NG_IEC61850_REPORT_PEER_ADDR")?.parse()?;
    if !target.ip().is_loopback() {
        return Err(anyhow!("report test peer must use loopback"));
    }
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    if !matches!(edition.as_str(), "ed1" | "ed2" | "ed21") {
        return Err(anyhow!("unsupported report peer edition"));
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_port = listener.local_addr()?.port();
    let reverse_next_pair = Arc::new(AtomicBool::new(false));
    let reverse = Arc::clone(&reverse_next_pair);
    let duplicate_next_report = Arc::new(AtomicBool::new(false));
    let duplicate = Arc::clone(&duplicate_next_report);
    let arm_reverse = Arc::clone(&reverse_next_pair);
    let arm_duplicate = Arc::clone(&duplicate_next_report);
    let proxy = tokio::spawn(async move {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(target).await?;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut server_reader, mut server_writer) = server.into_split();
        let upstream = tokio::spawn(async move {
            loop {
                let frame = match read_tpkt(&mut client_reader).await {
                    Ok(frame) => frame,
                    Err(cause)
                        if cause.downcast_ref::<IoError>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
                            )
                        }) =>
                    {
                        break;
                    }
                    Err(cause) => return Err(cause),
                };
                if frame
                    .windows(b"$RptEna".len())
                    .any(|part| part == b"$RptEna")
                {
                    arm_reverse.store(true, Ordering::SeqCst);
                }
                if frame.windows(b"$GI".len()).any(|part| part == b"$GI") {
                    arm_duplicate.store(true, Ordering::SeqCst);
                    arm_reverse.store(true, Ordering::SeqCst);
                }
                server_writer.write_all(&frame).await?;
            }
            Ok::<(), AnyhowError>(())
        });
        let mut reordered_pairs = 0usize;
        let mut duplicated_reports = 0usize;
        loop {
            let frame = match read_tpkt(&mut server_reader).await {
                Ok(frame) => frame,
                Err(cause)
                    if reordered_pairs == 2
                        && cause.downcast_ref::<IoError>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
                            )
                        }) =>
                {
                    break;
                }
                Err(cause) => return Err(cause),
            };
            if reverse.swap(false, Ordering::SeqCst) {
                let report =
                    timeout(Duration::from_secs(2), read_tpkt(&mut server_reader)).await??;
                client_writer.write_all(&report).await?;
                if duplicate.swap(false, Ordering::SeqCst) {
                    client_writer.write_all(&report).await?;
                    duplicated_reports += 1;
                }
                client_writer.write_all(&frame).await?;
                reordered_pairs += 1;
                if reordered_pairs == 2 {
                    break;
                }
                continue;
            }
            client_writer.write_all(&frame).await?;
        }
        match io::copy(&mut server_reader, &mut client_writer).await {
            Ok(_) => {}
            Err(cause) if cause.kind() == StdErrorKind::ConnectionReset => {}
            Err(cause) => return Err(cause.into()),
        }
        upstream.await??;
        Ok::<(usize, usize), AnyhowError>((reordered_pairs, duplicated_reports))
    });

    let mut config = configuration(proxy_port)?;
    config.limits.max_interleaved_events = 1;
    let stream = TcpStream::connect(("127.0.0.1", proxy_port)).await?;
    let mut link = Link::new(
        MeteredStream::new(stream, Arc::new(NoopSouthwardTransportMeter)),
        &config,
        1,
        5000,
    )?;
    let cancel = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    link.establish(
        &config,
        Purpose::Acquisition(CollectionType::Collection),
        deadline,
        &cancel,
    )
    .await?;
    let report_block = "LLN0$BR$LLN0_Events_BuffRep01";
    let binding = Binding::new(
        "LLN0$RP$brcbEV1".into(),
        "SampleIEDDevice1/LLN0$dataset1".into(),
        1,
        vec![
            "SampleIEDDevice1/LLN0$ST$Mod$q".into(),
            "SampleIEDDevice1/MMXU1$ST$Mod$q".into(),
            "SampleIEDDevice1/MMXU1$CF$Mod$ctlModel".into(),
        ],
        true,
        ReportLimits::default(),
    )?;
    if edition != "ed1" {
        let reserve = Request::Write {
            access: VariableAccess::Explicit(
                vec![ObjectName::Domain {
                    domain: Cow::Borrowed("SampleIEDDevice1"),
                    item: Cow::Owned(format!("{report_block}$ResvTms")),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
            values: vec![Data::Integer(60)],
        };
        let bytes = query_for_report_test(
            &mut link,
            &reserve,
            deadline,
            &cancel,
            &config.limits,
            |frame| {
                Err(association::error(format!(
                    "report before reservation: {:?}",
                    frame.report().access
                )))
            },
        )
        .await?;
        assert!(matches!(
            mms::decode(&bytes, link.codec_limits(), &mut association::budget()?)?,
            CodecPdu::Response {
                service: CodecResponse::Write { results },
                ..
            } if results == [WriteResult::Success]
        ));
    }

    let enable = Request::Write {
        access: VariableAccess::Explicit(
            vec![ObjectName::Domain {
                domain: Cow::Borrowed("SampleIEDDevice1"),
                item: Cow::Owned(format!("{report_block}$RptEna")),
            }]
            .into_iter()
            .map(Into::into)
            .collect(),
        ),
        values: vec![Data::Boolean(true)],
    };
    let mut reports = 0usize;
    let bytes = query_for_report_test(
        &mut link,
        &enable,
        deadline,
        &cancel,
        &config.limits,
        |frame| {
            let parsed = report::decode(frame.into_report(), 3, ReportLimits::default())
                .map_err(association::error)?;
            if binding.validate(&parsed) != Err(Issue::BufferOverflow)
                || parsed.members.len() != 3
                || parsed.members.iter().any(|member| {
                    !member
                        .reason
                        .as_ref()
                        .is_some_and(|reason| reason.integrity && !reason.general_interrogation)
                })
            {
                return Err(association::error(
                    "report differs from the active independent-peer binding",
                ));
            }
            reports += 1;
            Ok(())
        },
    )
    .await?;
    assert_eq!(reports, 1);
    assert!(matches!(
        mms::decode(&bytes, link.codec_limits(), &mut association::budget()?)?,
        CodecPdu::Response {
            service: CodecResponse::Write { results },
            ..
        } if results == [WriteResult::Success]
    ));
    let gi = Request::Write {
        access: VariableAccess::Explicit(
            vec![ObjectName::Domain {
                domain: Cow::Borrowed("SampleIEDDevice1"),
                item: Cow::Owned(format!("{report_block}$GI")),
            }]
            .into_iter()
            .map(Into::into)
            .collect(),
        ),
        values: vec![Data::Boolean(true)],
    };
    let outcome =
        query_for_report_test(&mut link, &gi, deadline, &cancel, &config.limits, |frame| {
            let parsed = report::decode(frame.into_report(), 3, ReportLimits::default())
                .map_err(association::error)?;
            if let Err(issue) = binding.validate(&parsed) {
                return Err(association::error(issue));
            }
            if parsed.members.len() != 3
                || parsed.members.iter().any(|member| {
                    !member.reason.as_ref().is_some_and(|reason| {
                        reason.general_interrogation && !reason.integrity && !reason.unknown_set
                    })
                })
            {
                return Err(association::error("invalid GI report reason or coverage"));
            }
            Ok(())
        })
        .await;
    let Err(cause) = outcome else {
        return Err(anyhow!(
            "duplicated GI report did not exceed the event budget"
        ));
    };
    assert!(format!("{cause}").contains("interleaved MMS event budget exceeded"));
    assert!(link.poisoned());
    drop(link);
    let (reordered, duplicated) = timeout(Duration::from_secs(2), proxy).await???;
    assert_eq!(reordered, 2);
    assert_eq!(duplicated, 1);
    Ok(())
}

/// Native selected read points are built through the actual product converter.
fn engineering_report_handle(
    port: u16,
    nested_arrays: bool,
) -> AnyhowResult<(MmsHandle, Arc<Ingress>)> {
    let mut points = Vec::new();
    for (id, reference, fc, mut value_path, data_type, quality_path, time_path) in [
        (
            3,
            "PlantDomain/GGIO1.Ind",
            "ST",
            vec![PathStep::Component("stVal".into())],
            DataType::Boolean,
            Some(vec![PathStep::Component("q".into())]),
            Some(vec![PathStep::Component("t".into())]),
        ),
        (
            4,
            "PlantDomain/GGIO1.Vector",
            "MX",
            vec![
                PathStep::Component("mag".into()),
                PathStep::Index(0),
                PathStep::Component("f".into()),
            ],
            DataType::Float32,
            None,
            None,
        ),
        (
            5,
            "PlantDomain/GGIO1.Vector",
            "MX",
            vec![
                PathStep::Component("mag".into()),
                PathStep::Index(1),
                PathStep::Component("f".into()),
            ],
            DataType::Float32,
            None,
            None,
        ),
    ] {
        if nested_arrays && id != 3 {
            value_path.insert(2, PathStep::Index(if id == 4 { 0 } else { 1 }));
        }
        points.push(Iec61850Converter.convert_runtime_point(PointModel {
            id,
            device_id: 2,
            name: format!("selected-{id}"),
            key: format!("selected-{id}"),
            r#type: DataPointType::Telemetry,
            data_type,
            access_mode: AccessMode::Read,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            driver_config: serde_json::to_value(PointConfig::Read(ReadPointConfig {
                object_reference: reference.into(),
                functional_constraint: fc.into(),
                value_path,
                quality_path,
                time_path,
            }))?,
        })?);
    }
    let (mut context, _, ingress) = fixture(port, Vec::new())?;
    context.devices = vec![Arc::new(Device {
        id: 2,
        channel_id: 1,
        name: "engineering peer".into(),
        kind: "independent-ied".into(),
        logical_device: Arc::from("PlantDomain"),
        status: Status::Enabled,
    })];
    context.points_by_device = HashMap::from([(2, points)]);
    let old = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("engineering channel"))?;
    let mut config = old.config.clone();
    let reference = |item: &str| MmsReference {
        domain: "PlantDomain".into(),
        item: item.into(),
    };
    config.report_sources = vec![ReportSource {
        rcb: reference("LLN0$RP$urEvents01"),
        kind: ReportKind::Unbuffered,
        report_id: "ArrayEvents".into(),
        data_set: reference("LLN0$Events"),
        conf_rev: 7,
        reservation: ReservationPolicy::UrUnreserved,
        members: vec![
            ReportMember {
                variable: reference("GGIO1$ST$Ind$q"),
                selection: Vec::new(),
            },
            ReportMember {
                variable: reference("GGIO1$ST$Ind$stVal"),
                selection: Vec::new(),
            },
            ReportMember {
                variable: reference("GGIO1$ST$Ind$stVal"),
                selection: Vec::new(),
            },
            ReportMember {
                variable: reference("GGIO1$MX$Vector$mag"),
                selection: vec![PathStep::Index(0), PathStep::Component("f".into())],
            },
            ReportMember {
                variable: reference("GGIO1$MX$Vector$mag"),
                selection: vec![PathStep::Index(1), PathStep::Component("f".into())],
            },
            ReportMember {
                variable: reference("GGIO1$ST$Ind"),
                selection: Vec::new(),
            },
        ],
        points: vec![
            ReportPoint {
                point_id: 3,
                value_member: 2,
                quality_member: Some(5),
                time_member: Some(5),
            },
            ReportPoint {
                point_id: 4,
                value_member: 3,
                quality_member: None,
                time_member: None,
            },
            ReportPoint {
                point_id: 5,
                value_member: 4,
                quality_member: None,
                time_member: None,
            },
        ],
    }];
    if nested_arrays {
        for member in &mut config.report_sources[0].members[3..5] {
            let index = match member.selection.first() {
                Some(PathStep::Index(index)) => *index,
                _ => return Err(anyhow!("nested fixture member index absent")),
            };
            member.selection.insert(1, PathStep::Index(index));
        }
    }
    config.validate(CollectionType::Report)?;
    let channel = Arc::new(MmsChannel {
        id: old.id,
        name: old.name.clone(),
        driver_id: old.driver_id,
        collection_type: CollectionType::Report,
        report_type: old.report_type,
        period: None,
        status: old.status,
        connection_policy: old.connection_policy.clone(),
        config,
    });
    context.runtime_channel = Arc::clone(&channel) as Arc<dyn RuntimeChannel>;
    let catalog = Arc::new(MmsCatalog::new(&context, &channel)?);
    Ok((
        MmsHandle::new(
            channel,
            catalog,
            Arc::clone(&ingress) as Arc<dyn SampleIngress>,
            context.pending_ingress.clone(),
        ),
        ingress,
    ))
}

#[test]
fn duplicate_members_and_selected_indices_have_exact_configuration_and_projection_paths(
) -> AnyhowResult<()> {
    let (handle, _) = engineering_report_handle(15000, false)?;
    let source = &handle.channel.config.report_sources[0];
    assert_eq!(source.members.len(), 6);
    assert_eq!(source.members[1].to_string(), source.members[2].to_string());
    assert_eq!(
        source.members[3].to_string(),
        "PlantDomain/GGIO1$MX$Vector$mag(0)$f"
    );
    assert!(handle.catalog.reports[0].points[1].value.path.is_empty());
    assert_eq!(
        handle.catalog.reports[0].points[0]
            .quality
            .as_ref()
            .context("FCD quality")?
            .path,
        [PathStep::Component("q".into())]
    );
    let mut old = serde_json::to_value(&handle.channel.config)?;
    old["reportSources"][0]["members"][0] =
        serde_json::json!({"domain":"PlantDomain","item":"GGIO1$ST$Ind$q"});
    assert!(serde_json::from_value::<MmsConfig>(old).is_err());
    let mut wrong = handle.channel.config.clone();
    wrong.report_sources[0].members[3].selection[0] = PathStep::Index(1);
    let wrong_channel = MmsChannel {
        id: handle.channel.id,
        name: handle.channel.name.clone(),
        driver_id: handle.channel.driver_id,
        collection_type: handle.channel.collection_type,
        report_type: handle.channel.report_type,
        period: None,
        status: handle.channel.status,
        connection_policy: handle.channel.connection_policy.clone(),
        config: wrong,
    };
    let (mut context, _, _) = fixture(15000, Vec::new())?;
    context.devices = handle
        .catalog
        .devices
        .values()
        .map(|device| Arc::clone(device) as Arc<dyn RuntimeDevice>)
        .collect();
    context.points_by_device = HashMap::from([(
        2,
        handle
            .catalog
            .points
            .iter()
            .map(|point| Arc::clone(point) as Arc<dyn RuntimePoint>)
            .collect(),
    )]);
    assert!(MmsCatalog::new(&context, &wrong_channel).is_err());
    Ok(())
}

#[test]
fn selected_member_type_views_share_the_verified_tree_and_reject_out_of_range() -> AnyhowResult<()>
{
    let limits = Limits::default();
    let root = Arc::new(Shape::Array {
        count: 3,
        element: Box::new(Shape::Structure(vec![(
            Some(Arc::from("f")),
            Shape::Float32,
        )])),
    });
    let mut charged = 0;
    let left = MemberType::new(
        Arc::clone(&root),
        &[PathStep::Index(0), PathStep::Component("f".into())],
        &limits,
        &mut charged,
    )?;
    let right = MemberType::new(
        Arc::clone(&root),
        &[PathStep::Index(1), PathStep::Component("f".into())],
        &limits,
        &mut charged,
    )?;
    assert!(ptr::eq(left.shape()?, right.shape()?));
    assert_eq!(Arc::strong_count(&root), 3);
    assert!(MemberType::new(
        Arc::clone(&root),
        &[PathStep::Index(3)],
        &limits,
        &mut charged
    )
    .is_err());
    assert_eq!(Arc::strong_count(&root), 3);
    let small = Limits {
        max_schema_bytes: 1,
        ..limits
    };
    assert!(MemberType::new(root, &[PathStep::Index(0)], &small, &mut 0).is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires fixed independent engineering-test-peer on loopback"]
async fn reference_peer_duplicate_and_array_members_activate_and_publish_a_precise_gi(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_ENGINEERING_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("engineering peer must be loopback"));
    }
    let nested_arrays =
        env::var("NG_IEC61850_ENGINEERING_PEER_DIMENSIONS").is_ok_and(|value| value == "2");
    let (handle, ingress) = engineering_report_handle(address.port(), nested_arrays)?;
    let (mut link, deadline) = report_link(address.port(), &handle).await?;
    let cancel = CancellationToken::new();
    let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
    assert_eq!(verified.reports.len(), 1);
    assert_eq!(verified.reports[0].projection.member_count(), 6);
    if nested_arrays {
        let request = Request::Read {
            specification_with_result: false,
            access: VariableAccess::Explicit(vec![VariableDefinition {
                name: ObjectName::Domain {
                    domain: Cow::Borrowed("PlantDomain"),
                    item: Cow::Borrowed("GGIO1$MX$Vector"),
                },
                alternate_access: None,
            }]),
        };
        let ticket = link.submit(&request, deadline, &cancel).await?;
        let mut payload = link.receive_payload().await?;
        let (raw, outcome) = link.classify(&mut payload)?;
        assert!(matches!(outcome,ReceiveOutcome::Matched {ticket:actual,..} if actual==ticket));
        assert!(
            matches!(link.classify(&mut payload), Err(DriverError::SessionError(message)) if message.contains("already processed"))
        );
        let Pdu::Response {
            service: Response::Read { results, .. },
            ..
        } = mms::decode(&raw, link.codec_limits(), &mut association::budget()?)?
        else {
            return Err(anyhow!("nested Read response absent"));
        };
        let [AccessResult::Success(Data::Structure(fields))] = results.as_slice() else {
            return Err(anyhow!("nested FCD value absent"));
        };
        let [Data::Array(rows)] = fields.as_slice() else {
            return Err(anyhow!("nested mag array absent"));
        };
        assert_eq!(rows.len(), 2);
        for row in rows {
            let Data::Array(values) = row else {
                return Err(anyhow!("nested inner row absent"));
            };
            assert_eq!(values.len(), 3);
        }
    }
    let mut writer = link.activate()?;
    let mut early = report_owner::activate(
        &mut link,
        &mut writer,
        &mut verified.reports,
        &handle.catalog,
        &handle.channel.config,
        Duration::from_secs(3),
        &cancel,
    )
    .await?;
    let mut gi = GiOwner {
        link: &mut link,
        writer: &mut writer,
        setups: &verified.reports,
        catalog: &handle.catalog,
        channel: &handle.channel.config,
        early: &mut early,
        active: &mut [],
        ingress: handle.ingress.as_ref(),
        generation: GENERATION,
        cancel: &cancel,
    };
    let evidence = gi.request(0).await?;
    let active = evidence.admit_baseline(
        &verified.reports[0],
        &handle.catalog,
        handle.ingress.as_ref(),
        GENERATION,
    )?;
    assert_eq!(active.source_index, 0);
    let accepted = ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("baseline poisoned"))?;
    let observed = accepted
        .iter()
        .flat_map(|batch| samples(batch))
        .collect::<Vec<_>>();
    assert_eq!(observed.len(), 3);
    assert!(observed
        .iter()
        .all(|sample| sample.freshness == Freshness::Current));
    assert!(
        observed
            .iter()
            .any(|sample| sample.point_id == 3
                && matches!(sample.value, Some(NGValue::Boolean(true))))
    );
    assert!(observed.iter().any(|sample| sample.point_id == 4
        && matches!(sample.value, Some(NGValue::Float32(value)) if value == 1.25)));
    assert!(observed.iter().any(|sample| sample.point_id == 5
        && matches!(sample.value, Some(NGValue::Float32(value)) if value == 2.5)));
    drop(accepted);
    drop(writer);
    drop(link);
    Ok(())
}

/// The pinned publisher's incomplete optional DataRef must not weaken production binding.
#[tokio::test]
#[ignore = "requires original fixed engineering-test-peer with DataRef enabled"]
async fn reference_peer_incomplete_array_dataref_is_rejected_before_any_current_sample(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_ENGINEERING_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("engineering peer must be loopback"));
    }
    let (handle, ingress) = engineering_report_handle(address.port(), false)?;
    let (mut link, deadline) = report_link(address.port(), &handle).await?;
    let cancel = CancellationToken::new();
    let mut verified = session::verify(&mut link, &handle, deadline, &cancel).await?;
    let mut writer = link.activate()?;
    let mut early = report_owner::activate(
        &mut link,
        &mut writer,
        &mut verified.reports,
        &handle.catalog,
        &handle.channel.config,
        Duration::from_secs(3),
        &cancel,
    )
    .await?;
    let mut gi = GiOwner {
        link: &mut link,
        writer: &mut writer,
        setups: &verified.reports,
        catalog: &handle.catalog,
        channel: &handle.channel.config,
        early: &mut early,
        active: &mut [],
        ingress: handle.ingress.as_ref(),
        generation: GENERATION,
        cancel: &cancel,
    };
    let error = gi
        .request(0)
        .await
        .err()
        .context("incomplete indexed reference was accepted")?;
    assert!(error.to_string().contains("DataReference(3)"), "{error}");
    assert!(ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("baseline poisoned"))?
        .is_empty());
    assert!(ingress
        .patches
        .lock()
        .map_err(|_| anyhow!("patches poisoned"))?
        .is_empty());
    drop(writer);
    drop(link);
    Ok(())
}

/// A real report source may not bypass the host's global projection budget.
#[tokio::test]
#[ignore = "requires a dedicated fixed-commit libIEC61850 report peer"]
async fn reference_peer_report_pending_budget_precedes_projection_and_connected() -> AnyhowResult<()>
{
    let address: SocketAddr = env::var("NG_IEC61850_READY_PEER_ADDR")?.parse()?;
    assert!(address.ip().is_loopback());
    let (mut context, ingress) = two_source_report_context(
        address.port(),
        buffered_reservation(&env::var("NG_IEC61850_PEER_EDITION")?)
            .context("unsupported report budget peer edition")?,
    )?;
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
            .expect("test budget admission")
    };
    context.pending_ingress = budget.clone();
    let connector = MmsConnector::new(context).await?;
    let params = SupervisorParams {
        retry_policy: RetryPolicy::no_retry(),
        ..SupervisorParams::default()
    };
    let (supervisor, mut states) = SupervisorLoop::new_noop(
        connector,
        params,
        Some(Arc::clone(&ingress) as Arc<dyn SampleIngress>),
    );
    let supervisor = Arc::new(supervisor);
    let task = Arc::clone(&supervisor).start();
    let observed = timeout(Duration::from_secs(8), async {
        loop {
            let phase = states.borrow().phase;
            if matches!(phase, Phase::Connected | Phase::Failed) {
                return Ok::<_, AnyhowError>(phase);
            }
            states.changed().await?;
        }
    })
    .await;
    let terminal = states.borrow().clone();
    task.stop().await?;
    let phase = observed.context("report pending-budget startup deadline")??;
    assert_ne!(
        phase,
        Phase::Connected,
        "MMS report became Connected without pending ingress admission"
    );
    assert_eq!(phase, Phase::Failed);
    assert!(
        format!("{terminal:?}").contains("pending ingress"),
        "startup failed for an unrelated prerequisite: {terminal:?}"
    );
    assert!(supervisor.load_handle().is_none());
    assert!(ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("report ingress poisoned"))?
        .is_empty());
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Live report descriptor credit belongs to the actual association owner.
#[tokio::test]
#[ignore = "requires a dedicated fixed-commit libIEC61850 report peer"]
async fn reference_peer_report_global_staging_credit_lives_until_native_owner_stop(
) -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_READY_PEER_ADDR")?.parse()?;
    assert!(address.ip().is_loopback());
    let (context, ingress) = two_source_report_context(
        address.port(),
        buffered_reservation(&env::var("NG_IEC61850_PEER_EDITION")?)
            .context("unsupported report budget peer edition")?,
    )?;
    let budget = context.pending_ingress.clone();
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    let (supervisor, task, handle) = ready(context).await?;
    let live_charge = budget.used_bytes();
    let baselines = ingress
        .accepted
        .lock()
        .map_err(|_| anyhow!("live report baselines poisoned"))?
        .len();
    task.stop().await?;
    assert!(
        live_charge > ByteBudget::control_bytes().expect("root layout"),
        "live report descriptors had no actual global admission owner"
    );
    assert_eq!(baselines, 2);
    assert!(supervisor.load_handle().is_none());
    assert!(handle.live.load().is_none());
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout"),
        "native report owner retained credit after joined shutdown"
    );
    Ok(())
}

/// One native member remains one immutable binary allocation across logical aliases.
#[test]
fn report_physical_binary_aliases_share_one_admitted_backing() -> AnyhowResult<()> {
    let (mut context, _) =
        report_context(102, ReportKind::Unbuffered, ReservationPolicy::UrUnreserved)?;
    let points = context
        .points_by_device
        .get_mut(&2)
        .context("report alias device")?;
    points.push(point(4, DataType::Binary, false)? as Arc<dyn RuntimePoint>);
    points.push(point(5, DataType::Binary, false)? as Arc<dyn RuntimePoint>);
    let previous = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("report alias channel"))?;
    let mut config = previous.config.clone();
    for point_id in [4, 5] {
        config.report_sources[0].points.push(ReportPoint {
            point_id,
            value_member: 0,
            quality_member: None,
            time_member: None,
        });
    }
    let channel = MmsChannel {
        id: previous.id,
        name: previous.name.clone(),
        driver_id: previous.driver_id,
        collection_type: CollectionType::Report,
        report_type: previous.report_type,
        period: None,
        status: previous.status,
        connection_policy: previous.connection_policy.clone(),
        config,
    };
    let catalog = MmsCatalog::new(&context, &channel)?;
    let projection = ReportProjection::compile(
        vec![Shape::Bits(-13), Shape::Bits(-13), Shape::Signed(8)]
            .into_iter()
            .map(|shape| MemberType::new(Arc::new(shape), &[], &channel.config.limits, &mut 0))
            .collect::<DriverResult<Vec<_>>>()?,
        &catalog.reports[0],
        &catalog,
        &mut 0,
        &channel.config.limits,
        context.pending_ingress.clone(),
    )?;
    let mut staged = StagedFields::new(&projection)?;
    let descriptor_charge = context.pending_ingress.used_bytes();
    let raw = captured_report_vector("information_report_urcb_ed2")?;
    let frame = UnconfirmedFrame::decode(&raw, MmsLimits::default(), &mut association::budget()?)?;
    let mut report = report::decode(frame.into_report(), 3, ReportLimits::default())?;
    report.members.retain(|member| member.index == 0);
    projection.stage(
        &[report],
        &[Decision {
            member_index: 0,
            disposition: Disposition::Use,
        }],
        Utc::now(),
        &mut staged,
        &catalog,
    )?;
    // BitString quality is two payload octets plus its unused-bit prefix.
    let one_body = 3 + 4 * mem::size_of::<usize>();
    assert_eq!(
        context.pending_ingress.used_bytes(),
        descriptor_charge + one_body,
        "aliases charged the same physical MMS report body more than once"
    );
    let baseline = projection.baseline(staged, &catalog, GENERATION, 1)?;
    let [NorthwardData::Telemetry(data)] = baseline.data() else {
        return Err(anyhow!("report aliases lost telemetry grouping"));
    };
    assert_eq!(data.values.len(), 3);
    let mut pointer = None;
    for sample in &data.values {
        let Some(NGValue::Binary(value)) = &sample.value else {
            return Err(anyhow!("report alias lost binary representation"));
        };
        assert!(!value.is_empty());
        if let Some(pointer) = pointer {
            assert_eq!(
                value.as_ptr(),
                pointer,
                "aliases copied the same physical MMS report field"
            );
        } else {
            pointer = Some(value.as_ptr());
        }
    }
    Ok(())
}
