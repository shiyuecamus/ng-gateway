#[cfg(unix)]
use bytes::Bytes;
use ng_driver_iec104::connection::{
    monitor::{Event, Receiver},
    state::{ConnectionConfig, ConnectionLifecycle},
    Connection, ConnectionTask, ReceivedAsdu,
};
use ng_gateway_models::{
    control::{
        binding::{ControlBinding, ControlFootprint},
        phase::ControlSendPhase,
    },
    generation::{ConfigEpoch, SessionEpoch},
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
    control::{
        ControlContext, ControlIdentity, ControlOutcome, ControlProgress, ControlTarget,
        ProtocolCompletion,
    },
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
};
use serde_json::Value as SerdeJsonValue;
#[cfg(unix)]
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
use ng_proto_iec104::interrogation::Conclusion;
use ng_proto_iec104::{
    asdu::{Address, Asdu, Cause, Identifier, Transmission, TypeId, VariableStructure},
    command::{
        Double, InitializationCause, Message as CommandMessage, Object as CommandObject,
        OutputMode, Regulating, Request, SetpointQualifier, Single, StepDirection, SwitchState,
        Value as CommandValue,
    },
    file::{
        Acknowledgement, Encoding as FileEncoding, Length, LogBoundary, Message as FileMessage,
        ReadyQualifier, Status, Value as FileValue,
    },
    information::{
        CounterReading, DoublePoint, NormalizedValue, OutputCircuits, ProtectionEvent,
        ProtectionQuality, QualityDescriptor, SinglePoint, StartEvents, StepPosition,
    },
    monitoring::{Encoding, Message, Value},
    parameter::{
        Encoding as ParameterEncoding, Message as ParameterMessage, Qualifier,
        Value as ParameterValue,
    },
    security::{Encoding as SecurityEncoding, Message as SecurityMessage, Object},
    time::{Elapsed, Full, Partial, Source},
};
use std::{
    env,
    error::Error,
    net::SocketAddr,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{TcpListener, TcpStream},
    process::Command,
    time::{self as tokio_time, timeout},
};

/// Native reference evidence has a real retained bound; SQLite behavior is tested by Core/browser gates.
struct ReferenceProgress {
    /// Simulate a host cancellation intent that denies Operate but permits original Cancel.
    deny_operate: bool,
}
#[async_trait::async_trait]
impl ControlProgress for ReferenceProgress {
    async fn validate_completion_evidence(&self, evidence: SerdeJsonValue) -> DriverResult<()> {
        let bytes = serde_json::to_vec(&evidence)
            .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        if bytes.len() > 16384 {
            return Err(DriverError::ValidationError(
                "reference completion exceeds audit budget".into(),
            ));
        }
        Ok(())
    }
    async fn record_dispatch(&self, phase: ControlSendPhase) -> DriverResult<()> {
        if phase == ControlSendPhase::Operate && self.deny_operate {
            return Err(DriverError::InvalidStateError(
                "original selection was cancelled by the fixture operator".into(),
            ));
        }
        Ok(())
    }
    async fn record_awaiting_termination(&self, _: SerdeJsonValue) -> DriverResult<()> {
        Ok(())
    }
    async fn record_termination(
        &self,
        completion: ProtocolCompletion,
        evidence: SerdeJsonValue,
    ) -> DriverResult<()> {
        if completion != ProtocolCompletion::Succeeded || evidence.is_null() {
            return Err(DriverError::ValidationError(
                "independent positive completion absent".into(),
            ));
        }
        Ok(())
    }
    async fn record_selected(&self, evidence: SerdeJsonValue) -> DriverResult<()> {
        if evidence.is_null() {
            Err(unexpected_progress())
        } else {
            Ok(())
        }
    }
    async fn record_release_pending(&self, _: ControlOutcome) -> DriverResult<()> {
        Err(unexpected_progress())
    }
    async fn record_selection_released(&self, _: SerdeJsonValue) -> DriverResult<()> {
        Err(unexpected_progress())
    }
    async fn record_selection_cancelled(&self, evidence: SerdeJsonValue) -> DriverResult<()> {
        if evidence.is_null() {
            Err(unexpected_progress())
        } else {
            Ok(())
        }
    }
}
fn unexpected_progress() -> DriverError {
    DriverError::InvalidStateError("unexpected independent execute progress".into())
}

fn control_context(deny_operate: bool) -> Result<ControlContext, Box<dyn Error>> {
    // This standalone fixture owns its receiving domain; it is not a host identity witness.
    let fixture_original = ByteBudget::try_new(1024 * 1024)?;
    let receiving = Shared::try_new(&fixture_original, || {
        DataLease::from(ByteLease::new(fixture_original.clone()))
    })?;
    Ok(ControlContext::new(
        ControlIdentity {
            operation_id: "00000000-0000-0000-0000-000000000001".parse()?,
            principal: Arc::from("independent-reference"),
            scope: Arc::from("lab"),
            idempotency_key: "native-vector".parse().expect("fixture key"),
        },
        ControlTarget {
            channel_id: 1i32.try_into().expect("valid fixture channel_id"),
            device_id: 2i32.try_into().expect("valid fixture device_id"),
            binding: ControlBinding {
                authority_id: "00000000-0000-0000-0000-000000000002".parse()?,
                footprints: vec![ControlFootprint::WholeAuthority],
                requires_termination: true,
                requires_release: false,
            },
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
        Instant::now() + Duration::from_secs(3),
        CancellationToken::new(),
        Arc::new(ReferenceProgress { deny_operate }),
        receiving,
    ))
}

/// A fixed unmodified public implementation drives the real TCP/STARTDT/parser ownership chain.
#[tokio::test]
#[ignore = "requires the pinned independently built public lib60870 fixture"]
async fn independent_lib60870_starts_transfers_and_closes_owned_runtime(
) -> Result<(), Box<dyn Error>> {
    let binary = env::var("NG_IEC104_REFERENCE_PEER_BIN")?;
    for ioa in [7u32, 0x010007, 0xffffff] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        drop(listener);
        let mut peer = Command::new(&binary)
            .arg(address.port().to_string())
            .arg(ioa.to_string())
            .arg("monitoring")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let result = async {
            let stdout = peer.stdout.take().ok_or("peer stdout missing")?;
            let mut lines = BufReader::new(stdout).lines();
            assert_eq!(
                timeout(Duration::from_secs(5), lines.next_line())
                    .await??
                    .as_deref(),
                Some("ready")
            );
            let (session, event_loop) = connect_owned(address).await?;
            let cancel = event_loop.cancel_token();
            let io = event_loop.spawn();
            let observation = async {
                assert!(
                    timeout(
                        Duration::from_secs(3),
                        session.wait_for_state(ConnectionLifecycle::Active)
                    )
                    .await?
                );
                let mut receiver = session
                    .take_monitoring()
                    .await
                    .ok_or("ASDU receiver missing")?;
                let asdu = timeout(Duration::from_secs(3), next_record(&mut receiver))
                    .await?
                    .ok_or("ASDU channel closed")?
                    .asdu;
                assert_eq!(asdu.identifier.type_id, TypeId::M_SP_NA_1);
                assert_eq!(asdu.identifier.common_address, 1);
                let bytes = ioa.to_le_bytes();
                assert_eq!(asdu.raw.as_ref(), &[bytes[0], bytes[1], bytes[2], 1]);
                let points = Message::try_from((asdu.identifier, asdu.raw.as_ref()))?
                    .into_iter()
                    .collect::<Vec<_>>();
                assert_eq!(points.len(), 1);
                assert_eq!(u32::from(points[0].address), ioa);
                let Value::Single(point) = points[0].value else {
                    return Err("single point absent".into());
                };
                assert_eq!(u8::from(point), 1);
                for (position, base) in [(-64, 0x40), (-1, 0x7f), (0, 0), (63, 0x3f)] {
                    for transient in [false, true] {
                        let step = timeout(Duration::from_secs(3), next_record(&mut receiver))
                            .await?
                            .ok_or("step ASDU absent")?
                            .asdu;
                        assert_eq!(step.identifier.type_id, TypeId::M_ST_NA_1);
                        let quality = if position == -1 && transient { 0x80 } else { 0 };
                        let octet = base | if transient { 0x80 } else { 0 };
                        assert_eq!(
                            step.raw.as_ref(),
                            &[bytes[0], bytes[1], bytes[2], octet, quality]
                        );
                        let steps = Message::try_from((step.identifier, step.raw.as_ref()))?
                            .into_iter()
                            .collect::<Vec<_>>();
                        let step = steps.first().ok_or("decoded step absent")?;
                        assert_eq!(u32::from(step.address), ioa);
                        let Value::Step {
                            position: vti,
                            quality: qds,
                        } = step.value
                        else {
                            return Err("step value absent".into());
                        };
                        assert_eq!(vti.position(), position);
                        assert_eq!(vti.transient(), transient);
                        assert_eq!(u8::from(vti), octet);
                        assert_eq!(u8::from(qds), quality);
                    }
                }
                let timed = timeout(Duration::from_secs(3), next_record(&mut receiver))
                    .await?
                    .ok_or("timed ASDU absent")?
                    .asdu;
                assert_eq!(timed.identifier.type_id, TypeId::M_SP_TB_1);
                assert!(timed.identifier.transmission.test);
                assert!(!timed.identifier.transmission.negative);
                let timed_points = Message::try_from((timed.identifier, timed.raw.as_ref()))?
                    .into_iter()
                    .collect::<Vec<_>>();
                assert_eq!(u32::from(timed_points[0].address), ioa);
                let Some(Source::Full(time)) = timed_points[0].time else {
                    return Err("complete original CP56 time absent".into());
                };
                assert_eq!(<[u8; 7]>::from(time), [0xd2, 4, 0xd2, 0x83, 0xa5, 6, 26]);
                assert!(
                    time.fields().invalid && time.fields().substituted && time.fields().summer_time
                );
                for type_id in (1..=21u8).chain(30..=40) {
                    let asdu = timeout(Duration::from_secs(3), next_record(&mut receiver))
                        .await?
                        .ok_or("monitoring ASDU absent")?
                        .asdu;
                    assert_eq!(u8::from(asdu.identifier.type_id), type_id);
                    assert_eq!(asdu.identifier.originator, 9);
                    assert_eq!(asdu.identifier.common_address, 0x1234);
                    assert!(asdu.identifier.transmission.test);
                    assert!(!asdu.identifier.transmission.negative);
                    let ExpectedMonitoring {
                        value,
                        mut literal,
                        time,
                    } = ExpectedMonitoring::try_from(type_id)?;
                    match time {
                        None => {}
                        Some(Source::Partial(time)) => literal.extend(<[u8; 3]>::from(time)),
                        Some(Source::Full(time)) => literal.extend(<[u8; 7]>::from(time)),
                    }
                    let mut expected = vec![bytes[0], bytes[1], bytes[2]];
                    expected.extend(literal);
                    assert_eq!(asdu.raw.as_ref(), expected.as_slice(), "type{type_id}");
                    let objects = Message::try_from((asdu.identifier, asdu.raw.as_ref()))?
                        .into_iter()
                        .collect::<Vec<_>>();
                    assert_eq!(objects.len(), 1);
                    assert_eq!(u32::from(objects[0].address), ioa);
                    assert_eq!(objects[0].value, value, "type{type_id}");
                    assert_eq!(objects[0].time, time, "type{type_id}");
                    let mut encoded = [0; 64];
                    let used = Encoding {
                        identifier: asdu.identifier,
                        objects: &objects,
                    }
                    .write(&mut encoded)?;
                    assert_eq!(&encoded[..6], &[type_id, 1, 0x83, 9, 0x34, 0x12]);
                    assert_eq!(&encoded[6..used], expected.as_slice());
                }
                Ok::<_, Box<dyn Error>>(())
            }
            .await;
            cancel.cancel();
            timeout(Duration::from_secs(3), io).await??;
            assert_eq!(session.current_lifecycle(), ConnectionLifecycle::Closed);
            observation
        }
        .await;
        if peer.try_wait()?.is_none() {
            peer.start_kill()?;
        }
        timeout(Duration::from_secs(3), peer.wait()).await??;
        result?;
    }
    Ok(())
}

/// The independent public stack keeps a GI open while sending process data and
/// completing a distinct, explicitly granted physical command on the same TCP session.
#[cfg(unix)]
#[tokio::test]
#[ignore = "requires the source-pinned threadless interrogation peer"]
async fn independent_interrogation_preserves_monitoring_and_control_progress(
) -> Result<(), Box<dyn Error>> {
    let binary = env::var("NG_IEC104_INTERROGATION_PEER_BIN")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    drop(listener);
    let mut peer = Command::new(binary)
        .args([address.port().to_string(), "65543".into()])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let result = async {
        let stdout = peer
            .stdout
            .take()
            .ok_or("interrogation peer stdout missing")?;
        let mut lines = BufReader::new(stdout).lines();
        assert_eq!(
            timeout(Duration::from_secs(3), lines.next_line())
                .await??
                .as_deref(),
            Some("ready")
        );
        let (session, event_loop) = connect_owned(address).await?;
        let cancel = event_loop.cancel_token();
        let io = event_loop.spawn();
        let mut queries = JoinSet::new();
        let result = async {
            assert!(
                timeout(
                    Duration::from_secs(3),
                    session.wait_for_state(ConnectionLifecycle::Active)
                )
                .await?
            );
            let mut incoming = session
                .take_monitoring()
                .await
                .ok_or("reception source absent")?;
            let request =
                Asdu::try_from(Bytes::from_static(&[100, 1, 6, 0, 0x34, 0x12, 0, 0, 0, 20]))?;
            let native = Arc::clone(&session);
            queries.spawn(async move {
                native
                    .interrogate(
                        request,
                        Instant::now() + Duration::from_secs(5),
                        CancellationToken::new().into(),
                    )
                    .await
            });
            timeout(Duration::from_secs(2), async {
                while let Some(line) = lines.next_line().await? {
                    if line == "GI_HELD" {
                        return Ok::<(), Box<dyn Error>>(());
                    }
                }
                Err("GI was not held".into())
            })
            .await??;
            let first = timeout(Duration::from_secs(2), next_record(&mut incoming))
                .await?
                .ok_or("first source observation absent")?;
            let second = timeout(Duration::from_secs(2), next_record(&mut incoming))
                .await?
                .ok_or("second source observation absent")?;
            assert_eq!(first.asdu.identifier.common_address, 0x1234);
            assert_eq!(first.asdu.identifier.type_id, TypeId::M_SP_NA_1);
            assert_eq!(&first.asdu.raw[..3], &[0x17, 0, 1]);
            assert_ne!(first.asdu.raw, second.asdu.raw);
            assert!(first.received_at <= second.received_at);
            assert!(first.received_time <= second.received_time);
            assert!(queries.try_join_next().is_none());
            let control = Asdu::try_from(Request::try_from(CommandMessage::try_from((
                Identifier {
                    type_id: TypeId::C_SE_NA_1,
                    variable: VariableStructure::try_from((false, 1))?,
                    transmission: Transmission {
                        cause: Cause::Activation,
                        test: false,
                        negative: false,
                    },
                    originator: 0,
                    common_address: 0x1234,
                },
                CommandObject {
                    address: Address::try_from(65543)?,
                    value: CommandValue::Normalized {
                        value: NormalizedValue::from(16384_i16),
                        qualifier: SetpointQualifier::new(false, 0)?,
                    },
                    time: None,
                },
            ))?)?)?;
            let outcome = session
                .execute_control(
                    vec![control],
                    control_context(false)?,
                    ControlSendPhase::Action,
                )
                .await?;
            assert!(matches!(outcome, ControlOutcome::ProtocolSucceeded { .. }));
            assert!(queries.try_join_next().is_none());
            let pid = peer.id().ok_or("interrogation peer pid absent")?;
            assert!(Command::new("kill")
                .args(["-USR1", &pid.to_string()])
                .status()
                .await?
                .success());
            let completion = timeout(Duration::from_secs(2), queries.join_next())
                .await?
                .ok_or("query owner absent")???;
            assert_eq!(completion.result, Conclusion::Completed);
            assert_eq!(completion.acceptance.map(|facts| facts.0), Some(7));
            assert_eq!(completion.terminal.0, 10);
            let counter =
                Asdu::try_from(Bytes::from_static(&[101, 1, 6, 0, 0x34, 0x12, 0, 0, 0, 5]))?;
            let rejected = session
                .interrogate(
                    counter,
                    Instant::now() + Duration::from_secs(2),
                    CancellationToken::new().into(),
                )
                .await?;
            assert_eq!(rejected.result, Conclusion::Rejected(Cause::ActivationCon));
            assert_eq!(rejected.acceptance, None);
            assert_eq!(rejected.terminal.0, 71);
            Ok::<(), Box<dyn Error>>(())
        }
        .await;
        cancel.cancel();
        timeout(Duration::from_secs(2), io).await??;
        while let Some(completed) = timeout(Duration::from_secs(2), queries.join_next()).await? {
            let _expected_cancelled_read = completed?;
        }
        result
    }
    .await;
    if let Some(pid) = peer.id() {
        assert!(Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .await?
            .success());
    }
    let status = timeout(Duration::from_secs(3), peer.wait()).await??;
    assert!(status.success());
    result
}

/// Public lib60870 independently distinguishes Select, Execute and selection deactivation.
#[cfg(unix)]
#[tokio::test]
#[ignore = "requires the source-pinned threadless SBO interrogation peer"]
async fn independent_sbo_execute_and_cancel_preserve_distinct_native_services(
) -> Result<(), Box<dyn Error>> {
    for cancelled in [false, true] {
        let binary = env::var("NG_IEC104_INTERROGATION_PEER_BIN")?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        drop(listener);
        let mut peer = Command::new(binary)
            .args([address.port().to_string(), "65543".into(), "sbo".into()])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let result = async {
            let mut lines =
                BufReader::new(peer.stdout.take().ok_or("SBO peer stdout absent")?).lines();
            assert_eq!(
                timeout(Duration::from_secs(3), lines.next_line())
                    .await??
                    .as_deref(),
                Some("ready")
            );
            let (session, event_loop) = connect_owned(address).await?;
            let cancel = event_loop.cancel_token();
            let io = event_loop.spawn();
            let result = async {
                assert!(
                    timeout(
                        Duration::from_secs(3),
                        session.wait_for_state(ConnectionLifecycle::Active)
                    )
                    .await?
                );
                let request = Asdu::try_from(Bytes::from_static(&[
                    48, 1, 6, 0, 0x34, 0x12, 7, 0, 1, 0, 0x40, 0x80,
                ]))?;
                let outcome = timeout(
                    Duration::from_secs(3),
                    session.execute_control(
                        vec![request],
                        control_context(cancelled)?,
                        ControlSendPhase::ParameterWrite,
                    ),
                )
                .await??;
                if cancelled {
                    assert!(matches!(outcome, ControlOutcome::SelectionCancelled { .. }));
                } else {
                    assert!(matches!(outcome, ControlOutcome::ProtocolSucceeded { .. }));
                }
                let expected = if cancelled {
                    "SBO:CANCEL:OK"
                } else {
                    "SBO:EXECUTE:OK"
                };
                let mut selections = 0;
                timeout(Duration::from_secs(2), async {
                    while let Some(line) = lines.next_line().await? {
                        if line == "SBO:SELECT:OK" {
                            selections += 1;
                        }
                        if line == expected {
                            return Ok::<(), Box<dyn Error>>(());
                        }
                        assert!(!line.contains("INVALID"));
                        assert_ne!(
                            line,
                            if cancelled {
                                "SBO:EXECUTE:OK"
                            } else {
                                "SBO:CANCEL:OK"
                            }
                        );
                    }
                    Err("independent SBO witness absent".into())
                })
                .await??;
                assert_eq!(selections, 1);
                Ok::<(), Box<dyn Error>>(())
            }
            .await;
            cancel.cancel();
            timeout(Duration::from_secs(2), io).await??;
            result
        }
        .await;
        if let Some(pid) = peer.id() {
            assert!(Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status()
                .await?
                .success());
        }
        assert!(timeout(Duration::from_secs(3), peer.wait())
            .await??
            .success());
        result?;
    }
    Ok(())
}

/// Independent expected values retain their original wire octets and time layout.
struct ExpectedMonitoring {
    value: Value,
    literal: Vec<u8>,
    time: Option<Source>,
}

impl TryFrom<u8> for ExpectedMonitoring {
    type Error = Box<dyn Error>;
    fn try_from(type_id: u8) -> Result<Self, Self::Error> {
        let qds = QualityDescriptor::from(0xf1);
        let (value, literal) = match type_id {
            1 | 2 | 30 => (Value::Single(SinglePoint::from(0xf1)), vec![0xf1]),
            3 | 4 | 31 => (Value::Double(DoublePoint::from(0xf2)), vec![0xf2]),
            5 | 6 | 32 => (
                Value::Step {
                    position: StepPosition::new(-1, true)?,
                    quality: qds,
                },
                vec![0xff, 0xf1],
            ),
            7 | 8 | 33 => (
                Value::Bitstring {
                    bits: 0x89abcdef,
                    quality: qds,
                },
                vec![0xef, 0xcd, 0xab, 0x89, 0xf1],
            ),
            9 | 10 | 34 => (
                Value::Normalized {
                    value: i16::MIN.into(),
                    quality: Some(qds),
                },
                vec![0, 0x80, 0xf1],
            ),
            11 | 12 | 35 => (
                Value::Scaled {
                    value: -12345,
                    quality: qds,
                },
                vec![0xc7, 0xcf, 0xf1],
            ),
            13 | 14 | 36 => (
                Value::ShortFloat {
                    bits: (-2.5f32).to_bits(),
                    quality: qds,
                },
                vec![0, 0, 0x20, 0xc0, 0xf1],
            ),
            15 | 16 | 37 => (
                Value::Integrated(CounterReading::new(i32::MIN, 3, true, true, true)?),
                vec![0, 0, 0, 0x80, 0xe3],
            ),
            17 | 38 => (
                Value::ProtectionSingle {
                    event: ProtectionEvent::from(0x3a),
                    elapsed: Elapsed::from(1234),
                },
                vec![0x3a, 0xd2, 4],
            ),
            18 | 39 => (
                Value::ProtectionStart {
                    events: StartEvents::from(0x25),
                    quality: ProtectionQuality::from(0x38),
                    elapsed: Elapsed::from(1234),
                },
                vec![0x25, 0x38, 0xd2, 4],
            ),
            19 | 40 => (
                Value::ProtectionOutput {
                    circuits: OutputCircuits::from(9),
                    quality: ProtectionQuality::from(0x38),
                    elapsed: Elapsed::from(1234),
                },
                vec![9, 0x38, 0xd2, 4],
            ),
            20 => (
                Value::PackedStatus {
                    status: 0xa55a,
                    changed: 0x5aa5,
                    quality: qds,
                },
                vec![0x5a, 0xa5, 0xa5, 0x5a, 0xf1],
            ),
            21 => (
                Value::Normalized {
                    value: i16::MIN.into(),
                    quality: None,
                },
                vec![0, 0x80],
            ),
            _ => return Err("unexpected monitoring identity".into()),
        };
        let time = match type_id {
            2 | 4 | 6 | 8 | 10 | 12 | 14 | 16 | 17 | 18 | 19 => {
                Some(Source::Partial(Partial::from([0xd2, 4, 0xd2])))
            }
            30..=40 => Some(Source::Full(Full::from([0xd2, 4, 0xd2, 0x83, 0xa5, 6, 26]))),
            _ => None,
        };
        Ok(Self {
            value,
            literal,
            time,
        })
    }
}

/// The original manual GI/CI/single-control demo is replaced by an owned, source-pinned real TCP journey.
#[tokio::test]
#[ignore = "requires the freshly built independently pinned lib60870 fixture"]
async fn it_connects_and_subscribes_asdu_and_sends_single_cmd() -> Result<(), Box<dyn Error>> {
    let binary = env::var("NG_IEC104_REFERENCE_PEER_BIN")?;
    for ioa in [7u32, 0x010007, 0xffffff] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        drop(listener);
        let mut peer = Command::new(&binary)
            .args([
                address.port().to_string(),
                ioa.to_string(),
                "command".into(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let result = async {
            let stdout = peer.stdout.take().ok_or("peer stdout absent")?;
            let mut lines = BufReader::new(stdout).lines();
            assert_eq!(
                timeout(Duration::from_secs(5), lines.next_line())
                    .await??
                    .as_deref(),
                Some("ready")
            );
            let (session, event_loop) = connect_owned(address).await?;
            let cancel = event_loop.cancel_token();
            let io = event_loop.spawn();
            let result = async {
                assert!(
                    timeout(
                        Duration::from_secs(3),
                        session.wait_for_state(ConnectionLifecycle::Active)
                    )
                    .await?
                );
                let mut receiver = session.take_monitoring().await.ok_or("receiver absent")?;
                // The existing source/VTI/time baseline is independently checked by the monitoring journey.
                for _ in 0..10 {
                    timeout(Duration::from_secs(3), next_record(&mut receiver))
                        .await?
                        .ok_or("baseline absent")?;
                }
                let types = (45..=51u8)
                    .chain(58..=64)
                    .chain([70])
                    .chain(100..=107)
                    .collect::<Vec<_>>();
                for &type_id in &types {
                    let expected = ExpectedCommand::try_from(type_id)?;
                    let asdu = timeout(Duration::from_secs(3), next_record(&mut receiver))
                        .await?
                        .ok_or("command vector absent")?
                        .asdu;
                    assert_eq!(u8::from(asdu.identifier.type_id), type_id);
                    assert_eq!(asdu.identifier.originator, 9);
                    assert_eq!(asdu.identifier.common_address, 0x1234);
                    assert!(asdu.identifier.transmission.test);
                    assert!(!asdu.identifier.transmission.negative);
                    let expected_address = if expected.process || type_id == 102 {
                        ioa
                    } else {
                        0
                    };
                    let mut literal =
                        <[u8; 3]>::from(Address::try_from(expected_address)?).to_vec();
                    literal.extend(&expected.literal);
                    assert_eq!(asdu.raw.as_ref(), literal.as_slice(), "type{type_id}");
                    let facts = CommandMessage::try_from((asdu.identifier, asdu.raw.as_ref()))?;
                    assert_eq!(facts.object().value, expected.value);
                    assert_eq!(facts.object().time, expected.time);
                }
                for type_id in types
                    .into_iter()
                    .filter(|type_id| *type_id < 70 || matches!(*type_id, 100 | 101))
                {
                    let expected = ExpectedCommand::try_from(type_id)?;
                    let value = match expected.value {
                        CommandValue::Single(_) => {
                            CommandValue::Single(Single::new(true, false, OutputMode::ShortPulse))
                        }
                        CommandValue::Double(_) => CommandValue::Double(Double::new(
                            SwitchState::On,
                            false,
                            OutputMode::Persistent,
                        )),
                        CommandValue::Regulating(_) => CommandValue::Regulating(Regulating::new(
                            StepDirection::Lower,
                            false,
                            OutputMode::LongPulse,
                        )),
                        CommandValue::Normalized { value, .. } => CommandValue::Normalized {
                            value,
                            qualifier: SetpointQualifier::new(false, 0)?,
                        },
                        CommandValue::Scaled { value, .. } => CommandValue::Scaled {
                            value,
                            qualifier: SetpointQualifier::new(false, 0)?,
                        },
                        CommandValue::ShortFloat { bits, .. } => CommandValue::ShortFloat {
                            bits,
                            qualifier: SetpointQualifier::new(false, 0)?,
                        },
                        CommandValue::CounterInterrogation(_) => {
                            CommandValue::CounterInterrogation(5)
                        }
                        value => value,
                    };
                    let identifier = Identifier {
                        type_id: TypeId::try_from(type_id)?,
                        variable: VariableStructure::try_from((false, 1))?,
                        transmission: Transmission {
                            test: true,
                            negative: false,
                            cause: Cause::Activation,
                        },
                        originator: 9,
                        common_address: 0x1234,
                    };
                    let object = CommandObject {
                        address: Address::try_from(if expected.process { ioa } else { 0 })?,
                        value,
                        time: expected.time,
                    };
                    let message = CommandMessage::try_from((identifier, object))?;
                    let request = Request::try_from(message)?;
                    let asdu = Asdu::try_from(request)?;
                    if expected.process {
                        let outcome = session
                            .execute_control(
                                vec![asdu],
                                control_context(false)?,
                                ControlSendPhase::ParameterWrite,
                            )
                            .await?;
                        let ControlOutcome::ProtocolSucceeded { evidence, .. } = outcome else {
                            return Err(
                                format!("independent completion absent: {outcome:?}").into()
                            );
                        };
                        assert_eq!(evidence["commands"][0]["acceptance"][0], 0x87);
                        assert_eq!(evidence["commands"][0]["completion"][0], 0x8a);
                        assert_eq!(evidence["commands"][0]["result"], "protocolSucceeded");
                    } else {
                        session
                            .send_control_asdu(
                                asdu,
                                Instant::now() + Duration::from_secs(3),
                                CancellationToken::new(),
                            )
                            .await?;
                        for cause in [Cause::ActivationCon, Cause::ActivationTerm] {
                            let reply = timeout(Duration::from_secs(3), next_record(&mut receiver))
                                .await?
                                .ok_or("application response absent")?
                                .asdu;
                            assert_eq!(reply.identifier.type_id, identifier.type_id);
                            assert_eq!(reply.identifier.transmission.cause, cause);
                            assert!(!reply.identifier.transmission.negative);
                            assert!(reply.identifier.transmission.test);
                            assert_eq!(
                                CommandMessage::try_from((reply.identifier, reply.raw.as_ref()))?
                                    .object(),
                                object
                            );
                        }
                    }
                    assert_eq!(
                        timeout(Duration::from_secs(3), lines.next_line())
                            .await??
                            .as_deref(),
                        Some(
                            format!("REQUEST:{type_id}:{}:OK", u32::from(object.address)).as_str()
                        )
                    );
                }
                Ok::<_, Box<dyn Error>>(())
            }
            .await;
            cancel.cancel();
            timeout(Duration::from_secs(3), io).await??;
            assert_eq!(session.current_lifecycle(), ConnectionLifecycle::Closed);
            result
        }
        .await;
        if peer.try_wait()?.is_none() {
            peer.start_kill()?;
        }
        timeout(Duration::from_secs(3), peer.wait()).await??;
        result?;
    }
    Ok(())
}

/// Literal independent constructor values do not depend on the production format selector.
struct ExpectedCommand {
    value: CommandValue,
    literal: Vec<u8>,
    time: Option<Full>,
    process: bool,
}
impl TryFrom<u8> for ExpectedCommand {
    type Error = Box<dyn Error>;
    fn try_from(type_id: u8) -> Result<Self, Self::Error> {
        let qos = SetpointQualifier::new(true, 0)?;
        let time = Full::from([0xd2, 4, 18, 3, 0xa5, 6, 26]);
        let (value, mut literal) = match type_id {
            45 | 58 => (
                CommandValue::Single(Single::new(true, true, OutputMode::ShortPulse)),
                vec![0x85],
            ),
            46 | 59 => (
                CommandValue::Double(Double::new(SwitchState::On, true, OutputMode::Persistent)),
                vec![0x8e],
            ),
            47 | 60 => (
                CommandValue::Regulating(Regulating::new(
                    StepDirection::Lower,
                    true,
                    OutputMode::LongPulse,
                )),
                vec![0x89],
            ),
            48 | 61 => (
                CommandValue::Normalized {
                    value: NormalizedValue::from(-16384),
                    qualifier: qos,
                },
                vec![0, 0xc0, 0x80],
            ),
            49 | 62 => (
                CommandValue::Scaled {
                    value: -12345,
                    qualifier: qos,
                },
                vec![0xc7, 0xcf, 0x80],
            ),
            50 | 63 => (
                CommandValue::ShortFloat {
                    bits: (-2.5f32).to_bits(),
                    qualifier: qos,
                },
                vec![0, 0, 0x20, 0xc0, 0x80],
            ),
            51 | 64 => (
                CommandValue::Bitstring(0x89abcdef),
                vec![0xef, 0xcd, 0xab, 0x89],
            ),
            70 => (
                CommandValue::Initialization(InitializationCause::from(0x82)),
                vec![0x82],
            ),
            100 => (CommandValue::Interrogation(36), vec![36]),
            101 => (CommandValue::CounterInterrogation(0xc5), vec![0xc5]),
            102 => (CommandValue::Read, vec![]),
            103 => (
                CommandValue::ClockSynchronization(time),
                <[u8; 7]>::from(time).to_vec(),
            ),
            104 => (CommandValue::Test(0x55aa), vec![0xaa, 0x55]),
            105 => (CommandValue::Reset(2), vec![2]),
            106 => (CommandValue::Delay(Elapsed::from(1234)), vec![0xd2, 4]),
            107 => (
                CommandValue::TimedTest {
                    sequence: 0x1234,
                    time,
                },
                {
                    let mut bytes = vec![0x34, 0x12];
                    bytes.extend(<[u8; 7]>::from(time));
                    bytes
                },
            ),
            _ => return Err("unexpected command identity".into()),
        };
        let timed = matches!(type_id, 58..=64).then_some(time);
        if let Some(time) = timed {
            literal.extend(<[u8; 7]>::from(time));
        }
        Ok(Self {
            value,
            literal,
            time: timed,
            process: type_id < 70,
        })
    }
}

/// Public C constructors exercise all parameter/file/statistics formats through the actual TCP adapter.
#[tokio::test]
#[ignore = "requires the pinned independently built public lib60870 fixture"]
async fn independent_extension_objects_preserve_complete_wire_fields() -> Result<(), Box<dyn Error>>
{
    let binary = env::var("NG_IEC104_REFERENCE_PEER_BIN")?;
    for ioa in [7u32, 0x010007, 0xffffff] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        drop(listener);
        let mut peer = Command::new(&binary)
            .arg(address.port().to_string())
            .arg(ioa.to_string())
            .arg("extension")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let result = async {
            let stdout = peer.stdout.take().ok_or("peer stdout missing")?;
            let mut lines = BufReader::new(stdout).lines();
            assert_eq!(
                timeout(Duration::from_secs(5), lines.next_line())
                    .await??
                    .as_deref(),
                Some("ready")
            );
            let (session, event_loop) = connect_owned(address).await?;
            let cancel = event_loop.cancel_token();
            let io = event_loop.spawn();
            let observation = async {
                assert!(
                    timeout(
                        Duration::from_secs(3),
                        session.wait_for_state(ConnectionLifecycle::Active)
                    )
                    .await?
                );
                let mut rx = session.take_monitoring().await.ok_or("receiver missing")?;
                for _ in 0..10 {
                    timeout(Duration::from_secs(3), next_record(&mut rx))
                        .await?
                        .ok_or("baseline absent")?;
                }
                let time = Full::from([0xd2, 4, 0xd2, 0x83, 0xa5, 6, 26]);
                for kind in [
                    41, 110, 111, 112, 113, 120, 121, 122, 123, 124, 125, 126, 127,
                ] {
                    let asdu = timeout(Duration::from_secs(3), next_record(&mut rx))
                        .await?
                        .ok_or("extension absent")?
                        .asdu;
                    assert_eq!(u8::from(asdu.identifier.type_id), kind);
                    assert_eq!(
                        (asdu.identifier.common_address, asdu.identifier.originator),
                        (0x1234, 9)
                    );
                    assert!(
                        asdu.identifier.transmission.test && asdu.identifier.transmission.negative
                    );
                    assert_eq!(asdu.identifier.transmission.cause, Cause::FileTransfer);
                    assert_eq!(&asdu.raw[..3], &<[u8; 3]>::from(Address::try_from(ioa)?));
                    match kind {
                        41 => {
                            let objects =
                                SecurityMessage::try_from((asdu.identifier, asdu.raw.as_ref()))?
                                    .into_iter()
                                    .collect::<Vec<_>>();
                            assert_eq!(
                                objects,
                                vec![Object {
                                    address: Address::try_from(ioa)?,
                                    association_id: 0xbeef,
                                    counter: CounterReading::from([0xc7, 0xcf, 0xff, 0xff, 0xff]),
                                    time
                                }]
                            );
                            let mut encoded = [0; 256];
                            let used = SecurityEncoding {
                                identifier: asdu.identifier,
                                objects: &objects,
                            }
                            .write(&mut encoded)?;
                            assert_eq!(&encoded[6..used], asdu.raw.as_ref());
                        }
                        110..=113 => {
                            let objects =
                                ParameterMessage::try_from((asdu.identifier, asdu.raw.as_ref()))?
                                    .into_iter()
                                    .collect::<Vec<_>>();
                            assert_eq!(objects.len(), 1);
                            assert_eq!(u32::from(objects[0].address), ioa);
                            let expected = match kind {
                                110 => ParameterValue::Normalized {
                                    value: NormalizedValue::from(-16384),
                                    qualifier: Qualifier::from(0xc3),
                                },
                                111 => ParameterValue::Scaled {
                                    value: -12345,
                                    qualifier: Qualifier::from(0x84),
                                },
                                112 => ParameterValue::ShortFloat {
                                    bits: (-2.5f32).to_bits(),
                                    qualifier: Qualifier::from(0x43),
                                },
                                _ => ParameterValue::Activation(3),
                            };
                            assert_eq!(objects[0].value, expected);
                            let mut encoded = [0; 256];
                            let used = ParameterEncoding {
                                identifier: asdu.identifier,
                                objects: &objects,
                            }
                            .write(&mut encoded)?;
                            assert_eq!(&encoded[6..used], asdu.raw.as_ref());
                        }
                        _ => {
                            let objects =
                                FileMessage::try_from((asdu.identifier, asdu.raw.as_ref()))?
                                    .into_iter()
                                    .collect::<Vec<_>>();
                            assert_eq!(objects.len(), 1);
                            assert_eq!(u32::from(objects[0].address), ioa);
                            let expected = match kind {
                                120 => FileValue::Ready {
                                    file_name: 0xabcd,
                                    length: Length::from([0x56, 0x34, 0x12]),
                                    qualifier: ReadyQualifier::from(0x83),
                                },
                                121 => FileValue::SectionReady {
                                    file_name: 0xabcd,
                                    section: 0xef,
                                    length: Length::from([0x56, 0x34, 0x12]),
                                    qualifier: ReadyQualifier::from(0x84),
                                },
                                122 => FileValue::CallSelect {
                                    file_name: 0xabcd,
                                    section: 0xef,
                                    qualifier: 7,
                                },
                                123 => FileValue::Last {
                                    file_name: 0xabcd,
                                    section: 0xef,
                                    qualifier: 4,
                                    checksum: 0xa7,
                                },
                                124 => FileValue::Acknowledgement {
                                    file_name: 0xabcd,
                                    section: 0xef,
                                    qualifier: Acknowledgement::from(0x42),
                                },
                                125 => FileValue::Segment {
                                    file_name: 0xabcd,
                                    section: 0xef,
                                    data: &[0, 0x68, 0xff, 1, 0],
                                },
                                126 => FileValue::Directory {
                                    file_name: 0xabcd,
                                    length: Length::from([0x56, 0x34, 0x12]),
                                    status: Status::from(0xe3),
                                    creation_time: time,
                                },
                                _ => FileValue::QueryLog {
                                    file_name: 0xabcd,
                                    range_start: LogBoundary::from(time),
                                    range_stop: LogBoundary::from(Full::from([
                                        0xff, 0xff, 63, 31, 0, 0, 255,
                                    ])),
                                },
                            };
                            assert_eq!(objects[0].value, expected);
                            let mut encoded = [0; 256];
                            let used = FileEncoding {
                                identifier: asdu.identifier,
                                objects: &objects,
                            }
                            .write(&mut encoded)?;
                            assert_eq!(&encoded[6..used], asdu.raw.as_ref());
                        }
                    }
                }
                Ok::<(), Box<dyn Error>>(())
            }
            .await;
            cancel.cancel();
            timeout(Duration::from_secs(3), io).await??;
            assert_eq!(session.current_lifecycle(), ConnectionLifecycle::Closed);
            observation
        }
        .await;
        if peer.id().is_some() {
            let signaled = Command::new("kill")
                .arg("-TERM")
                .arg(peer.id().ok_or("peer PID missing")?.to_string())
                .status()
                .await?;
            assert!(signaled.success());
        }
        let stopped = timeout(Duration::from_secs(5), peer.wait()).await??;
        assert!(stopped.success());
        result?;
    }
    Ok(())
}

/// The test owns its peer transport; production transport creation belongs to Connector.
async fn connect_owned(
    address: SocketAddr,
) -> Result<(Arc<Connection>, ConnectionTask), Box<dyn Error>> {
    let stream = tokio_time::timeout(Duration::from_secs(5), TcpStream::connect(address)).await??;
    stream.set_nodelay(true)?;
    Ok(Connection::with_stream(ConnectionConfig::default(), stream))
}

/// An unexpected gap invalidates this independent wire comparison.
async fn next_record(stream: &mut Receiver) -> Option<ReceivedAsdu> {
    match stream.recv().await? {
        Event::Frame(record) => Some(record),
        Event::Gap(_) => None,
    }
}
