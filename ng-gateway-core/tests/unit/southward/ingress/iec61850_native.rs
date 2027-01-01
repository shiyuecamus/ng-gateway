//! Real Core admission through the process-resident IEC 61850 dynamic library.

use super::*;
use crate::southward::loader::SouthwardLoader;
use bytes::Bytes;
use ng_gateway_common::log::control::LogControlRuntime;
use ng_gateway_domain::{
    domain::{driver::DriverArtifactIdentity, native_artifact::NativeImageLimits},
    enums::common::SourceType,
    lifecycle::installation::RuntimePaths,
    settings::LoggingControl,
};
use ng_gateway_native::plugin_identity::resident::NativeImageRegistry;
use ng_gateway_runtime::execution::ProcessMemory;
use ng_proto_iec61850::{
    asn1::{DecodeBudget, EmbeddedValue, Limits as DecodeLimits},
    mms::{
        codec::{self as mms, Limits as MmsLimits, ObjectName, Pdu, Request, VariableAccess},
        data::Data,
        report::{self, Limits as ReportLimits},
    },
    presentation::codec::{
        self as presentation, Limits as PresentationLimits, Ppdu, Service, UserData,
    },
    session::codec::{self as session, DecodeBudget as SessionDecodeBudget, Limits, Spdu},
    transport::{Reassembler, Tpdu, TransportLimits},
};
use socket2::SockRef;
use std::{
    env, future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    iter,
    net::SocketAddr,
    path::PathBuf,
    process::{self, Command},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};
use tokio::{
    io::{self as tokio_io, copy_bidirectional, AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::{self, timeout, Instant},
};
use tokio_util::sync::CancellationToken;

async fn read_native_tpkt(reader: &mut (impl AsyncRead + Unpin)) -> StdResult<Vec<u8>> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header).await?;
    let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
    if header[0] != 3 || header[1] != 0 || length < header.len() {
        return Err(IoError::new(
            StdErrorKind::InvalidData,
            "invalid TPKT header",
        ));
    }
    let mut frame = vec![0u8; length];
    frame[..header.len()].copy_from_slice(&header);
    reader.read_exact(&mut frame[header.len()..]).await?;
    Ok(frame)
}

fn signal_overflow_peer(pid: u32, signal: &str) -> StdResult<()> {
    if pid == 0 || pid == process::id() {
        return Err(IoError::new(
            StdErrorKind::InvalidInput,
            "invalid isolated peer PID",
        ));
    }
    let status = Command::new("kill")
        .arg(signal)
        .arg(pid.to_string())
        .status()?;
    if !status.success() {
        return Err(IoError::other("isolated peer signal failed"));
    }
    Ok(())
}

#[derive(Debug)]
enum ReportEvent {
    Anchor([u8; 8]),
    Data {
        entry: Option<[u8; 8]>,
        gi: bool,
        sequence: u16,
    },
}

/// Decode the actual three-member reference dataset, independently of driver state.
fn report_event(
    packet: &[u8],
    assembly: &mut Reassembler,
) -> Result<Option<ReportEvent>, Box<dyn Error + Send + Sync>> {
    let Tpdu::Data {
        end_of_tsdu,
        payload,
    } = Tpdu::decode(Bytes::copy_from_slice(&packet[4..]))?
    else {
        return Ok(None);
    };
    let Some(tsdu) = assembly.push(end_of_tsdu, payload)? else {
        return Ok(None);
    };
    let Spdu::Data(data) =
        session::decode_tsdu(&tsdu, &mut SessionDecodeBudget::new(Limits::default())?)?
    else {
        return Ok(None);
    };
    let mut budget = DecodeBudget::new(DecodeLimits::default())?;
    let Ppdu::Data(UserData::Fully(mut values)) = presentation::decode(
        data,
        Service::Data { simple: false },
        PresentationLimits::default(),
        &mut budget,
    )?
    else {
        return Err("expected one MMS presentation context".into());
    };
    if values.len() != 1 || values[0].context_id != 3 {
        return Err("mismatched MMS context".into());
    }
    let EmbeddedValue::SingleAsn1(value) = values.remove(0).value else {
        return Err("missing MMS value".into());
    };
    let raw = data
        .get(value.offset..)
        .and_then(|s| s.get(..value.encoded_len))
        .ok_or("invalid MMS bounds")?;
    match mms::decode(raw, MmsLimits::default(), &mut budget)? {
        Pdu::Request {
            service:
                Request::Write {
                    access: VariableAccess::Explicit(names),
                    values,
                },
            ..
        } if names.iter().any(
            |v| matches!(&v.name, ObjectName::Domain { item, .. } if item.ends_with("$EntryID")),
        ) =>
        {
            let [Data::OctetString(id)] = values.as_slice() else {
                return Err("unexpected EntryID write".into());
            };
            if names.len() != 1
                || !matches!(&names[0].name, ObjectName::Domain { domain, item }
                if domain == "SampleIEDDevice1" && item == "LLN0$BR$LLN0_Events_BuffRep01$EntryID")
            {
                return Err("EntryID written outside the exact BRCB".into());
            }
            Ok(Some(ReportEvent::Anchor(id[..].try_into()?)))
        }
        Pdu::Unconfirmed(info) => {
            let row = report::decode(info, 3, ReportLimits::default())?;
            let gi = !row.members.is_empty()
                && row
                    .members
                    .iter()
                    .all(|m| m.reason.as_ref().is_some_and(|r| r.general_interrogation));
            let entry = match row.id.as_ref() {
                "LLN0$RP$brcbEV1" => Some(
                    row.entry_id
                        .as_deref()
                        .ok_or("no buffered entry")?
                        .try_into()?,
                ),
                "LLN0$RP$urcbEV1" if row.entry_id.is_none() => None,
                _ => return Err("unrelated report identity".into()),
            };
            let sequence = u16::try_from(row.sequence_number.ok_or("no SqNum")?)?;
            Ok(Some(ReportEvent::Data {
                entry,
                gi,
                sequence,
            }))
        }
        _ => Ok(None),
    }
}

#[derive(Default, Debug)]
struct Replay {
    accepted: Option<[u8; 8]>,
    interrupted: Option<[u8; 8]>,
    requested: Option<[u8; 8]>,
    replayed: bool,
    buffered_gi: usize,
    unbuffered_gi: usize,
    interruptions: Vec<(bool, u16, u16)>,
}

// The first loss is a transport break. The remaining cases leave TCP open
// until the driver detects the faulty stream and closes the association.
const STREAM_FAULTS: [(bool, bool); 4] =
    [(true, true), (true, false), (false, true), (false, false)];

async fn report_relay(
    listener: TcpListener,
    peer: SocketAddr,
    armed: &AtomicUsize,
    trace: &mut Replay,
) -> StdResult<()> {
    for association in 0..=STREAM_FAULTS.len() + 1 {
        let injected = AtomicBool::new(false);
        let (mut client, _) = listener.accept().await?;
        let mut server = TcpStream::connect(peer).await?;
        let (mut cr, mut cw) = client.split();
        let (mut sr, mut sw) = server.split();
        let upstream = async {
            let mut assembly =
                Reassembler::new(TransportLimits::default()).map_err(IoError::other)?;
            loop {
                let frame = read_native_tpkt(&mut cr).await?;
                if let Some(ReportEvent::Anchor(id)) =
                    report_event(&frame, &mut assembly).map_err(IoError::other)?
                {
                    if association == 1 && trace.requested.replace(id).is_some() {
                        return Err(IoError::other("duplicate resume request"));
                    }
                }
                sw.write_all(&frame).await?;
            }
        };
        let downstream = async {
            let mut withheld = None;
            let mut assembly =
                Reassembler::new(TransportLimits::default()).map_err(IoError::other)?;
            loop {
                let frame = read_native_tpkt(&mut sr).await?;
                if let Some(ReportEvent::Data {
                    entry,
                    gi,
                    sequence,
                }) = report_event(&frame, &mut assembly).map_err(IoError::other)?
                {
                    let ready = armed.load(Ordering::Acquire) == association + 1;
                    if gi {
                        if entry.is_some() {
                            trace.buffered_gi += 1;
                        } else {
                            trace.unbuffered_gi += 1;
                        }
                    } else if association == 0 {
                        if let Some(id) = entry {
                            if ready {
                                trace.interrupted = Some(id);
                                return Ok::<(), IoError>(());
                            }
                            trace.accepted = Some(id);
                        }
                    } else {
                        if association == 1 && entry.is_some() && entry == trace.interrupted {
                            trace.replayed = true;
                        }
                        if let Some(&(buffered, duplicate)) = STREAM_FAULTS
                            .get(association - 1)
                            .filter(|(br, _)| ready && *br == entry.is_some())
                        {
                            if duplicate {
                                cw.write_all(&frame).await?;
                            } else if withheld.is_none() {
                                withheld = Some(sequence);
                                continue;
                            }
                            let first = withheld.unwrap_or(sequence);
                            if !duplicate
                                && (u32::from(first) + 1) % (if buffered { 65536 } else { 256 })
                                    != u32::from(sequence)
                            {
                                return Err(IoError::other(
                                    "independent station skipped a sequence",
                                ));
                            }
                            trace.interruptions.push((buffered, first, sequence));
                            cw.write_all(&frame).await?;
                            injected.store(true, Ordering::Release);
                            return future::pending().await;
                        }
                    }
                }
                cw.write_all(&frame).await?;
            }
        };
        tokio::select! {
            result = upstream => {
                if !injected.load(Ordering::Acquire)
                    || !matches!(&result, Err(e) if matches!(e.kind(), StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset)) {
                    return result;
                }
            }
            result = downstream => result?,
        }
    }
    Err(IoError::other("unexpected end of final association"))
}

#[tokio::test]
#[ignore = "requires the matching native cohort and a fixed-commit external reporting peer"]
async fn native_iec_report_gi_changes_dispatch_and_disconnect_stale_are_host_owned(
) -> Result<(), Box<dyn Error>> {
    let peer: SocketAddr = env::var("NG_IEC61850_CORE_PEER_ADDR")?.parse()?;
    if !peer.ip().is_loopback() {
        return Err("native IEC test peer must use loopback".into());
    }
    let library = PathBuf::from(env::var("NG_IEC61850_NATIVE_PATH")?);
    if !library.is_absolute() || !library.is_file() {
        return Err("native IEC library path must be an existing absolute file".into());
    }
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    let buffered_policy = match edition.as_str() {
        "ed1" => serde_json::json!({"kind":"brImplicitNoReservationField"}),
        "ed2" | "ed21" => serde_json::json!({"kind":"brTimed","seconds":60}),
        _ => return Err("unsupported native IEC peer edition".into()),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let armed = Arc::new(AtomicUsize::new(0));
    let cut = Arc::clone(&armed);
    let stop = CancellationToken::new();
    let proxy_stop = stop.clone();
    let proxy = tokio::spawn(async move {
        let mut trace = Replay::default();
        tokio::select! {
            biased;
            _ = proxy_stop.cancelled() => Ok::<_, IoError>(trace),
            result = report_relay(listener, peer, &cut, &mut trace) => {
                result.map(|()| trace)
            }
        }
    });

    let fixture = Fixture::new(DataType::Binary, Southward::default())?;
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: 128 * 1024 * 1024,
            max_image_bytes: 128 * 1024 * 1024,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(fixture.manager.allocation_budget.clone()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let probe = images.probe_driver(&library, SourceType::BuiltIn).await?;
    if probe.driver_type != "iec61850" {
        return Err("native library is not the IEC driver".into());
    }
    let identity = DriverArtifactIdentity {
        checksum: probe.checksum,
        driver_type: probe.driver_type,
        version: probe.version,
        boot_contract: probe.boot_contract,
        sdk_version: probe.sdk_version,
        os_type: probe.os_type.into(),
        os_arch: probe.os_arch.into(),
        size: probe.size,
    };
    fixture.manager.southward_registry.remove(&1);
    let loader = SouthwardLoader::new(
        Arc::clone(&fixture.manager.southward_registry),
        Arc::clone(&images),
        fixture.manager.host_runtime.clone(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    loader
        .load_driver_library(&library, 1, SourceType::BuiltIn, &identity)
        .await?;

    let (mut channel, mut topology) = desired_topology(9, Status::Enabled);
    let backoff = &mut channel.connection_policy.backoff;
    backoff.max_attempts = Some(3);
    backoff.initial_interval_ms = 1000;
    backoff.max_interval_ms = 1000;
    backoff.randomization_factor = 0.0;
    channel.name = "IEC report peer".into();
    let reference = |item: &str| serde_json::json!({"domain":"SampleIEDDevice1","item":item});
    let members = ["LLN0$ST$Mod$q", "MMXU1$ST$Mod$q", "MMXU1$CF$Mod$ctlModel"]
        .into_iter()
        .map(|item| serde_json::json!({"variable":reference(item),"selection":[]}))
        .collect::<Vec<_>>();
    let source = |kind: &str, rcb: &str, report_id: &str, reservation, point_id, member| {
        serde_json::json!({
            "rcb":reference(rcb),
            "kind":kind,
            "reportId":report_id,
            "dataSet":reference("LLN0$dataset1"),
            "confRev":1,
            "reservation":reservation,
            "members":members,
            "points":[{"pointId":point_id,"valueMember":member}]
        })
    };
    channel.driver_config = serde_json::json!({
        "protocol":"mms",
        "transport":{"kind":"tcp","host":"127.0.0.1","port":port},
        "association":{
            "callingTransport":"0001","calledTransport":"0001",
            "callingSession":"0001","calledSession":"0001",
            "callingPresentation":"00000001","calledPresentation":"00000001"
        },
        "reportSources":[
            source("buffered","LLN0$BR$LLN0_Events_BuffRep01","LLN0$RP$brcbEV1",buffered_policy,7,0),
            source("unbuffered","LLN0$RP$unbufEV1","LLN0$RP$urcbEV1",serde_json::json!({"kind":"urUnreserved"}),8,1)
        ]
    });
    topology[0].0.device_name = "IED".into();
    topology[0].0.driver_config = Some(serde_json::json!({"logicalDevice":"SampleIEDDevice1"}));
    topology[0].1[0].data_type = DataType::Binary;
    topology[0].1[0].driver_config = serde_json::json!({
        "kind":"read",
        "configuration":{
            "objectReference":"SampleIEDDevice1/LLN0.Mod",
            "functionalConstraint":"ST",
            "valuePath":["q"]
        }
    });
    let mut second = topology[0].1[0].clone();
    second.id = 8;
    second.name = "point-8".into();
    second.key = "point-8".into();
    second.driver_config = serde_json::json!({
        "kind":"read",
        "configuration":{
            "objectReference":"SampleIEDDevice1/MMXU1.Mod",
            "functionalConstraint":"ST",
            "valuePath":["q"]
        }
    });
    topology[0].1.push(second);

    let observed = async {
        let validated = fixture
            .manager
            .validate_staged_topology(topology_input(&channel, &topology))?;
        fixture.manager.revoke_channel_ingress(1)?;
        fixture.manager.stop_revoked_channel(1).await?;
        let prepared = fixture
            .manager
            .prepare_channel_activation(validated, 2, &fixture.bus)
            .await?;
        let installed = fixture
            .manager
            .install_channel_activations(
                fixture
                    .manager
                    .validate_install_batch(vec![prepared])
                    .map_err(|rejected| rejected.error)?,
            )
            .map_err(|rejected| rejected.error)?;
        if installed != [1] {
            return Err::<(), Box<dyn Error>>("native IEC channel was not installed".into());
        }
        if fixture.manager.start_activated_channel(1, 15_000).await?
            != ChannelActivationState::Ready
        {
            return Err("native IEC report channel did not become Ready".into());
        }
        let baseline = fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing GI baseline")?;
        for point_id in [7, 8] {
            let sample = baseline.telemetry_entries()[&point_id].sample.clone();
            if sample.freshness != Freshness::Current
                || !matches!(sample.value, Some(NGValue::Binary(_)))
                || sample.origin.source_epoch != Some(1)
            {
                return Err("GI point lacks a complete current report origin".into());
            }
        }
        let first_revision = baseline.telemetry_entries()[&7].observation_revision;
        let second_revision = baseline.telemetry_entries()[&8].observation_revision;
        let dispatches = fixture.manager.take_pending_canonical_batches();
        if dispatches.is_empty()
            || !dispatches.iter().any(|batch| {
                batch.entries.len() == 2
                    && batch.entries.iter().all(|entry| {
                        entry.scope == SnapshotScope::Telemetry
                            && entry.sample.freshness == Freshness::Current
                    })
            })
        {
            return Err("GI baseline did not reach northward snapshot dispatch".into());
        }
        let updated = timeout(Duration::from_secs(6), async {
            loop {
                if let Some(snapshot) = fixture.manager.get_device_snapshot(10) {
                    if snapshot.telemetry_entries()[&7].observation_revision > first_revision
                        && snapshot.telemetry_entries()[&8].observation_revision > second_revision
                    {
                        break snapshot;
                    }
                }
                fixture.bus.notified().await;
            }
        })
        .await?;
        if ![7, 8].into_iter().all(|point_id| {
            updated.telemetry_entries()[&point_id].sample.freshness == Freshness::Current
        }) || fixture.manager.take_pending_canonical_batches().is_empty()
        {
            return Err("live report patch did not reach Core and northward snapshot".into());
        }
        let mut first_epoch = updated.telemetry_entries()[&7]
            .sample
            .origin
            .session_epoch
            .ok_or("missing original report generation")?;
        for step in 0..=STREAM_FAULTS.len() {
            armed.store(step + 1, Ordering::Release);
            let stale =
                timeout(Duration::from_secs(6), async {
                    loop {
                        if let Some(snapshot) = fixture.manager.get_device_snapshot(10) {
                            if [7, 8].into_iter().all(|point_id| {
                                snapshot.telemetry_entries()[&point_id].sample.freshness
                                    == Freshness::Stale
                            }) && (step == 0
                                || fixture.manager.get_channel(1).is_some_and(|channel| {
                                    channel.state.phase == Phase::Reconnecting
                                        && channel.state.last_failure.as_ref().is_some_and(
                                            |cause| cause.summary.contains("SequenceGap"),
                                        )
                                }))
                            {
                                break snapshot;
                            }
                        }
                        tokio::select! {
                            _ = fixture.bus.notified() => {},
                            _ = time::sleep(Duration::from_millis(20)) => {},
                        }
                    }
                })
                .await?;
            if [7, 8]
                .into_iter()
                .any(|point_id| stale.telemetry_entries()[&point_id].sample.value.is_none())
            {
                return Err("disconnect lost the last observed point values".into());
            }
            let stale_batches = fixture.manager.take_pending_canonical_batches();
            for id in [7, 8] {
                if !stale_batches.iter().any(|b| {
                    b.entries
                        .iter()
                        .any(|e| e.sample.point_id == id && e.sample.freshness == Freshness::Stale)
                }) {
                    return Err("missing northward report gap".into());
                }
            }
            let recovered = timeout(Duration::from_secs(12), async {
                loop {
                    if let Some(current) = fixture.manager.get_device_snapshot(10) {
                        if [7, 8].into_iter().all(|id| {
                            let sample = &current.telemetry_entries()[&id].sample;
                            sample.freshness == Freshness::Current
                                && sample.origin.session_epoch.is_some_and(|e| e > first_epoch)
                        }) && fixture
                            .manager
                            .get_channel(1)
                            .is_some_and(|c| c.state.phase == Phase::Connected)
                        {
                            break current;
                        }
                    }
                    time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await?;
            let restored = fixture.manager.take_pending_canonical_batches();
            for id in [7, 8] {
                if !restored.iter().any(|b| {
                    b.entries.iter().any(|e| {
                        e.sample.point_id == id
                            && e.sample.freshness == Freshness::Current
                            && e.sample
                                .origin
                                .session_epoch
                                .is_some_and(|e| e > first_epoch)
                    })
                }) {
                    return Err("missing northward recovery after fresh GI".into());
                }
            }
            first_epoch = recovered.telemetry_entries()[&7]
                .sample
                .origin
                .session_epoch
                .ok_or("missing recovery generation")?;
        }
        Ok::<(), Box<dyn Error>>(())
    }
    .await;
    stop.cancel();
    let proxy_result = timeout(Duration::from_secs(3), proxy).await;
    let shutdown = fixture
        .manager
        .shutdown(Instant::now() + Duration::from_secs(10))
        .await;
    shutdown?;
    let trace = proxy_result???;
    observed?;
    let accepted = trace.accepted.ok_or("no live BRCB observation")?;
    let interrupted = trace.interrupted.ok_or("no withheld BRCB observation")?;
    assert_ne!(accepted, interrupted);
    assert_eq!(trace.requested, Some(accepted));
    assert!(trace.replayed);
    assert_eq!(trace.buffered_gi, STREAM_FAULTS.len() + 2);
    assert_eq!(trace.unbuffered_gi, STREAM_FAULTS.len() + 2);
    assert_eq!(trace.interruptions.len(), STREAM_FAULTS.len());
    for ((buffered, first, last), (br, duplicate)) in trace.interruptions.iter().zip(STREAM_FAULTS)
    {
        assert_eq!((*buffered, first == last), (br, duplicate));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires the matching native cohort and a fixed-commit buffered overflow peer"]
async fn native_iec_buffer_overflow_stales_then_recovers_only_after_a_new_gi(
) -> Result<(), Box<dyn Error>> {
    let peer: SocketAddr = env::var("NG_IEC61850_CORE_OVERFLOW_PEER_ADDR")?.parse()?;
    if !peer.ip().is_loopback() {
        return Err("native overflow peer must use loopback".into());
    }
    let pid: u32 = env::var("NG_IEC61850_CORE_OVERFLOW_PEER_PID")?.parse()?;
    if pid == 0 || pid == process::id() {
        return Err("native overflow peer PID is invalid".into());
    }
    let library = PathBuf::from(env::var("NG_IEC61850_NATIVE_PATH")?);
    if !library.is_absolute() || !library.is_file() {
        return Err("native IEC library path must be an existing absolute file".into());
    }
    let reservation = match env::var("NG_IEC61850_PEER_EDITION")?.as_str() {
        "ed1" => serde_json::json!({"kind":"brImplicitNoReservationField"}),
        "ed2" | "ed21" => serde_json::json!({"kind":"brTimed","seconds":60}),
        _ => return Err("unsupported native overflow peer edition".into()),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let stop_proxy = CancellationToken::new();
    let proxy_stop = stop_proxy.clone();
    let (pause_sender, mut pause_receiver) = oneshot::channel::<()>();
    let (paused_sender, paused_receiver) = oneshot::channel::<()>();
    let (resume_sender, mut resume_receiver) = oneshot::channel::<()>();
    let associations = Arc::new(AtomicUsize::new(0));
    let proxy_associations = Arc::clone(&associations);
    let proxy = tokio::spawn(async move {
        let mut paused_sender = Some(paused_sender);
        loop {
            let (mut client, _) = tokio::select! {
                biased;
                _ = proxy_stop.cancelled() => break,
                accepted = listener.accept() => accepted?,
            };
            let mut server = TcpStream::connect(peer).await?;
            let ordinal = proxy_associations.fetch_add(1, Ordering::AcqRel) + 1;
            if ordinal == 1 {
                SockRef::from(&server).set_recv_buffer_size(1024)?;
                let (mut client_reader, mut client_writer) = client.into_split();
                let (mut server_reader, mut server_writer) = server.into_split();
                let upstream = tokio::spawn(async move {
                    tokio_io::copy(&mut client_reader, &mut server_writer).await
                });
                let mut paused = false;
                loop {
                    let frame = tokio::select! {
                        biased;
                        _ = proxy_stop.cancelled() => break,
                        result = &mut pause_receiver, if !paused => {
                            result.map_err(|_| IoError::other("pause request was cancelled"))?;
                            paused = true;
                            paused_sender.take().ok_or_else(|| IoError::other("pause repeated"))?
                                .send(()).map_err(|_| IoError::other("pause observer vanished"))?;
                            tokio::select! {
                                biased;
                                _ = proxy_stop.cancelled() => break,
                                result = &mut resume_receiver => result.map_err(|_| IoError::other("resume request was cancelled"))?,
                            }
                            continue;
                        }
                        result = read_native_tpkt(&mut server_reader) => match result {
                            Ok(frame) => frame,
                            Err(cause) if matches!(cause.kind(), StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset) => break,
                            Err(cause) => return Err(cause),
                        },
                    };
                    if let Err(cause) = client_writer.write_all(&frame).await {
                        if matches!(
                            cause.kind(),
                            StdErrorKind::BrokenPipe | StdErrorKind::ConnectionReset
                        ) {
                            break;
                        }
                        return Err(cause);
                    }
                }
                upstream.abort();
                let _ = upstream.await;
            } else {
                tokio::select! {
                    biased;
                    _ = proxy_stop.cancelled() => break,
                    result = copy_bidirectional(&mut client, &mut server) => {
                        result?;
                    }
                }
            }
        }
        Ok::<usize, IoError>(proxy_associations.load(Ordering::Acquire))
    });

    let fixture = Fixture::new(DataType::Binary, Southward::default())?;
    let images = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: 128 * 1024 * 1024,
            max_image_bytes: 128 * 1024 * 1024,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(fixture.manager.allocation_budget.clone()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    let probe = images.probe_driver(&library, SourceType::BuiltIn).await?;
    if probe.driver_type != "iec61850" {
        return Err("native library is not the IEC driver".into());
    }
    let identity = DriverArtifactIdentity {
        checksum: probe.checksum,
        driver_type: probe.driver_type,
        version: probe.version,
        boot_contract: probe.boot_contract,
        sdk_version: probe.sdk_version,
        os_type: probe.os_type.into(),
        os_arch: probe.os_arch.into(),
        size: probe.size,
    };
    fixture.manager.southward_registry.remove(&1);
    let loader = SouthwardLoader::new(
        Arc::clone(&fixture.manager.southward_registry),
        Arc::clone(&images),
        fixture.manager.host_runtime.clone(),
        LogControlRuntime::new(LoggingControl::default().into()),
    );
    loader
        .load_driver_library(&library, 1, SourceType::BuiltIn, &identity)
        .await?;

    let (mut channel, mut topology) = desired_topology(9, Status::Enabled);
    channel.name = "IEC buffered overflow peer".into();
    let backoff = &mut channel.connection_policy.backoff;
    backoff.max_attempts = Some(3);
    backoff.initial_interval_ms = 3000;
    backoff.max_interval_ms = 3000;
    backoff.randomization_factor = 0.0;
    let reference = |item: &str| serde_json::json!({"domain":"SampleIEDDevice1","item":item});
    let members = iter::once("LLN0$ST$Mod$q".to_string())
        .chain((0..9).map(|index| format!("LLN0$ST$SegBlob$b{index}")))
        .map(|item| serde_json::json!({"variable":reference(&item),"selection":[]}))
        .collect::<Vec<_>>();
    channel.driver_config = serde_json::json!({
        "protocol":"mms",
        "transport":{"kind":"tcp","host":"127.0.0.1","port":port},
        "association":{
            "callingTransport":"0001","calledTransport":"0001",
            "callingSession":"0001","calledSession":"0001",
            "callingPresentation":"00000001","calledPresentation":"00000001"
        },
        "reportSources":[{
            "rcb":reference("LLN0$BR$segBRCB"),
            "kind":"buffered",
            "reportId":"LLN0$RP$segBRCB",
            "dataSet":reference("LLN0$segmented"),
            "confRev":1,
            "reservation":reservation,
            "members":members,
            "points":[{"pointId":7,"valueMember":0}]
        }]
    });
    topology[0].0.device_name = "IED".into();
    topology[0].0.driver_config = Some(serde_json::json!({"logicalDevice":"SampleIEDDevice1"}));
    topology[0].1[0].data_type = DataType::Binary;
    topology[0].1[0].driver_config = serde_json::json!({
        "kind":"read",
        "configuration":{
            "objectReference":"SampleIEDDevice1/LLN0.Mod",
            "functionalConstraint":"ST",
            "valuePath":["q"]
        }
    });

    let observed = async {
        let validated = fixture
            .manager
            .validate_staged_topology(topology_input(&channel, &topology))?;
        fixture.manager.revoke_channel_ingress(1)?;
        fixture.manager.stop_revoked_channel(1).await?;
        let prepared = fixture
            .manager
            .prepare_channel_activation(validated, 2, &fixture.bus)
            .await?;
        let installed = fixture
            .manager
            .install_channel_activations(
                fixture
                    .manager
                    .validate_install_batch(vec![prepared])
                    .map_err(|rejected| rejected.error)?,
            )
            .map_err(|rejected| rejected.error)?;
        if installed != [1] {
            return Err::<(), Box<dyn Error>>("native overflow channel was not installed".into());
        }
        if fixture.manager.start_activated_channel(1, 15_000).await?
            != ChannelActivationState::Ready
        {
            return Err("native overflow channel did not become Ready".into());
        }
        let baseline = fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing first GI baseline")?;
        let first = baseline.telemetry_entries()[&7].clone();
        if first.sample.freshness != Freshness::Current
            || !matches!(first.sample.value, Some(NGValue::Binary(_)))
        {
            return Err("first GI baseline is not Current".into());
        }
        let first_epoch = first
            .sample
            .origin
            .session_epoch
            .ok_or("first GI has no session epoch")?;
        fixture.manager.take_pending_canonical_batches();
        pause_sender
            .send(())
            .map_err(|_| "overflow proxy did not accept pause")?;
        timeout(Duration::from_secs(2), paused_receiver)
            .await
            .map_err(|_| IoError::other("native overflow proxy pause deadline elapsed"))??;
        signal_overflow_peer(pid, "-USR1")?;
        time::sleep(Duration::from_secs(5)).await;
        resume_sender
            .send(())
            .map_err(|_| "overflow proxy did not resume")?;
        let stale = timeout(Duration::from_secs(8), async {
            loop {
                if let (Some(snapshot), Some(channel)) = (
                    fixture.manager.get_device_snapshot(10),
                    fixture.manager.get_channel(1),
                ) {
                    let failure = channel
                        .state
                        .last_failure
                        .as_ref()
                        .map(|report| report.summary.as_ref());
                    if snapshot.telemetry_entries()[&7].sample.freshness == Freshness::Stale
                        && channel.state.phase == Phase::Reconnecting
                        && failure.is_some_and(|summary| summary.contains("BufferOverflow"))
                    {
                        break snapshot;
                    }
                }
                tokio::select! {
                    _ = fixture.bus.notified() => {},
                    _ = time::sleep(Duration::from_millis(20)) => {},
                }
            }
        })
        .await
        .map_err(|_| {
            let state = fixture.manager.get_channel(1).map(|channel| {
                format!("phase={:?} failure={:?}", channel.state.phase,
                    channel.state.last_failure.as_ref().map(|report| report.summary.as_ref()))
            });
            let freshness = fixture.manager.get_device_snapshot(10)
                .map(|snapshot| format!("{:?}", snapshot.telemetry_entries()[&7].sample.freshness));
            IoError::other(format!("overflow Stale deadline elapsed: {state:?}, freshness={freshness:?}, associations={}", associations.load(Ordering::Acquire)))
        })?;
        if stale.telemetry_entries()[&7].sample.value.is_none() {
            return Err("overflow stale transition erased the last observed value".into());
        }
        if !fixture
            .manager
            .take_pending_canonical_batches()
            .iter()
            .any(|batch| {
                batch.entries.iter().any(|entry| {
                    entry.scope == SnapshotScope::Telemetry
                        && entry.sample.freshness == Freshness::Stale
                })
            })
        {
            return Err("overflow Stale did not reach northward snapshot dispatch".into());
        }
        signal_overflow_peer(pid, "-USR2")?;
        let recovered = timeout(Duration::from_secs(12), async {
            loop {
                if let (Some(snapshot), Some(channel)) = (
                    fixture.manager.get_device_snapshot(10),
                    fixture.manager.get_channel(1),
                ) {
                    let sample = snapshot.telemetry_entries()[&7].sample.clone();
                    if channel.state.phase == Phase::Connected
                        && sample.freshness == Freshness::Current
                        && sample
                            .origin
                            .session_epoch
                            .is_some_and(|epoch| epoch > first_epoch)
                    {
                        break snapshot;
                    }
                }
                tokio::select! {
                    _ = fixture.bus.notified() => {},
                    _ = time::sleep(Duration::from_millis(20)) => {},
                }
            }
        })
        .await
        .map_err(|_| {
            let state = fixture.manager.get_channel(1).map(|channel| {
                format!("phase={:?} failure={:?}", channel.state.phase,
                    channel.state.last_failure.as_ref().map(|report| report.summary.as_ref()))
            });
            let freshness = fixture.manager.get_device_snapshot(10).map(|snapshot| {
                format!("{:?}, epoch={:?}", snapshot.telemetry_entries()[&7].sample.freshness,
                    snapshot.telemetry_entries()[&7].sample.origin.session_epoch)
            });
            IoError::other(format!("overflow recovery deadline elapsed: {state:?}, freshness={freshness:?}, associations={}", associations.load(Ordering::Acquire)))
        })?;
        if recovered.telemetry_entries()[&7].observation_revision <= stale.telemetry_entries()[&7].observation_revision
            || associations.load(Ordering::Acquire) < 2
            || !fixture
                .manager
                .take_pending_canonical_batches()
                .iter()
                .any(|batch| {
                    batch.entries.iter().any(|entry| {
                        entry.scope == SnapshotScope::Telemetry
                            && entry.sample.freshness == Freshness::Current
                            && entry
                                .sample
                                .origin
                                .session_epoch
                                .is_some_and(|epoch| epoch > first_epoch)
                    })
                })
        {
            return Err(
                "overflow recovered without a new association, GI and northward snapshot".into(),
            );
        }
        Ok::<(), Box<dyn Error>>(())
    }
    .await;
    let _ = signal_overflow_peer(pid, "-USR2");
    let shutdown = fixture
        .manager
        .shutdown(Instant::now() + Duration::from_secs(10))
        .await;
    stop_proxy.cancel();
    let proxy_result = timeout(Duration::from_secs(3), proxy).await;
    observed?;
    shutdown?;
    if proxy_result??? < 2 {
        return Err("native overflow test did not observe a reconnect".into());
    }
    Ok(())
}
