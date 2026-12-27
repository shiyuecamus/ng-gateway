//! Real Core admission through the process-resident IEC 61850 dynamic library.

use super::*;
use crate::southward::loader::SouthwardLoader;
use ng_gateway_common::log::control::LogControlRuntime;
use ng_gateway_domain::{
    domain::{driver::DriverArtifactIdentity, native_artifact::NativeImageLimits},
    enums::common::SourceType,
    lifecycle::installation::RuntimePaths,
    settings::LoggingControl,
};
use ng_gateway_native::plugin_identity::resident::NativeImageRegistry;
use socket2::SockRef;
use std::{
    env,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    iter,
    net::SocketAddr,
    path::PathBuf,
    process::{self, Command},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::{
    io::{self as tokio_io, copy_bidirectional, AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{oneshot, Notify},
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
    let close = Arc::new(Notify::new());
    let proxy_close = Arc::clone(&close);
    let proxy = tokio::spawn(async move {
        let (mut client, _) = listener.accept().await?;
        let mut server = TcpStream::connect(peer).await?;
        tokio::select! {
            biased;
            _ = proxy_close.notified() => Ok::<(), IoError>(()),
            result = copy_bidirectional(&mut client, &mut server) => result.map(|_| ()),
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
        &ng_gateway_runtime::execution::ProcessMemory::from(
            fixture.manager.allocation_budget.clone(),
        ),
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
                        || snapshot.telemetry_entries()[&8].observation_revision > second_revision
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
        close.notify_one();
        let stale = timeout(Duration::from_secs(6), async {
            loop {
                if let Some(snapshot) = fixture.manager.get_device_snapshot(10) {
                    if [7, 8].into_iter().all(|point_id| {
                        snapshot.telemetry_entries()[&point_id].sample.freshness == Freshness::Stale
                    }) {
                        break snapshot;
                    }
                }
                fixture.bus.notified().await;
            }
        })
        .await?;
        if [7, 8]
            .into_iter()
            .any(|point_id| stale.telemetry_entries()[&point_id].sample.value.is_none())
        {
            return Err("disconnect lost the last observed point values".into());
        }
        Ok::<(), Box<dyn Error>>(())
    }
    .await;
    close.notify_one();
    let proxy_result = timeout(Duration::from_secs(3), proxy).await;
    let shutdown = fixture
        .manager
        .shutdown(Instant::now() + Duration::from_secs(10))
        .await;
    observed?;
    proxy_result???;
    shutdown?;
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
        &ng_gateway_runtime::execution::ProcessMemory::from(
            fixture.manager.allocation_budget.clone(),
        ),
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
