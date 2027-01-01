#![cfg(target_os = "macos")]

use crate::receiver_fixture::{Host, Point};
use anyhow::{Error as AnyhowError, Result as AnyhowResult};
use group::{Context, Input, Limits as GroupLimits, Sources};
use ng_driver_iec61850::goose::{
    capture::{Opener, Policy, Stop},
    group,
    receiver::{self, Field, PointBinding},
    runtime::Runtime,
};
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    sample::{time::ProtocolTimeKind, Freshness},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    error::DriverError,
    ingress::{IngressGeneration, SampleIngress},
    southward::{
        transport::{ethernet::EthernetCaptureRegistry, noop::NoopSouthwardTransportMeter},
        RuntimeDevice, RuntimePoint,
    },
    transform::Transform,
};
use ng_proto_iec61850::{
    asn1::{retention::Limits as RetentionLimits, DecodeBudget, Limits as DecodeLimits},
    goose::{
        binding::Declaration,
        source::{Policy as SourcePolicy, Status},
        supervision::Policy as TimingPolicy,
        wire::{Envelope, EthernetHeader, Header, Limits as WireLimits, Vlan},
    },
    mms::{data::Data, model::Shape},
};
use receiver::{Input as ReceiverInput, Limits};
use std::{
    env,
    sync::Arc,
    time::{Duration, Instant as TimeInstant},
};
use tokio::{
    process::Command,
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;

#[path = "common/goose_receiver.rs"]
mod receiver_fixture;

/// The same source group/runtime accepts BPF input and isolates a quiet publisher during load.
#[tokio::test]
#[ignore = "requires existing BPF permissions and the isolated reference VM bridge"]
async fn macos_native_runtime_preserves_point_quality_and_independent_source_expiration(
) -> AnyhowResult<()> {
    let registry = EthernetCaptureRegistry::new(1, 16 * 1024 * 1024)?;
    let opener = Opener::default();
    let policy = Policy {
        interface: env::var("NG_IEC61850_MACOS_CAPTURE_INTERFACE")?,
        max_frame_bytes: 9216,
        kernel_buffer_bytes: 64 * 1024,
        max_batch_frames: 64,
        max_batch_bytes: 64 * 1024,
        max_timestamp_error_us: 2_000,
    };
    let capture = opener
        .open(
            policy,
            &registry,
            Arc::new(NoopSouthwardTransportMeter),
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(2),
        )
        .await?;
    let members: Arc<[Shape]> =
        Arc::from([Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean]);
    let device: Arc<dyn RuntimeDevice> = Arc::new(receiver_fixture::Device);
    let mut inputs = Vec::new();
    for (id, point_id, reference) in [
        ("quiet", 7, "FixtureLD/LLN0$GO$events"),
        ("busy", 8, "FixtureLD/LLN0$GO$others"),
    ] {
        let point: Arc<dyn RuntimePoint> = Arc::new(Point {
            id: point_id,
            key: format!("point-{point_id}"),
            transform: Transform::default(),
        });
        inputs.push(Input {
            id: Arc::from(id),
            model: ReceiverInput {
                declaration: Declaration {
                    ethernet: EthernetHeader {
                        source: [0x66, 0xf0, 0x8c, 0x41, 0x94, 0x39],
                        destination: [1, 12, 205, 1, 0, 1],
                        vlan: Vlan::Tagged {
                            identifier: 0,
                            priority: 5,
                            drop_eligible: false,
                        },
                    },
                    header: Header {
                        app_id: 0x1000,
                        reserved_one: 0,
                        reserved_two: 0,
                    },
                    control_block_reference: reference.into(),
                    data_set_reference: "FixtureLD/LLN0$values".into(),
                    goose_id: Some("fixture-events".into()),
                    configuration_revision: 42,
                    pdu_flag: false,
                    members: Arc::clone(&members),
                },
                policy: SourcePolicy {
                    timing: TimingPolicy {
                        tal_multiplier: 1,
                        offset_ms: 0,
                        max_tal_ms: 5000,
                    },
                    retention: RetentionLimits {
                        max_depth: 12,
                        max_nodes: 4096,
                        max_bytes: 64 * 1024,
                    },
                    recovery_confirmations: 2,
                },
                points: vec![PointBinding {
                    device: Arc::clone(&device),
                    point,
                    value: Field {
                        member_index: 0,
                        path: Vec::new(),
                    },
                    quality: Some(Field {
                        member_index: 1,
                        path: Vec::new(),
                    }),
                    time: Some(Field {
                        member_index: 2,
                        path: Vec::new(),
                    }),
                }],
                limits: Limits {
                    max_points: 1,
                    max_devices: 1,
                    max_model_bytes: 16 * 1024,
                    max_type_depth: 64,
                    max_type_nodes: 65_536,
                    max_output_bytes: 16 * 1024,
                },
            }
            .into(),
        });
    }
    let host = Arc::new(Host::default());
    let pending = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(128 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let sources = Sources::new(
        inputs,
        Context {
            channel_id: 1,
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            clock_origin: capture.clock_origin(),
            ingress: Arc::clone(&host) as Arc<dyn SampleIngress>,
            pending_samples: pending.clone(),
            ethernet: Arc::clone(&registry),
        },
        GroupLimits {
            max_sources: 2,
            max_points: 2,
            max_model_bytes: 128 * 1024,
            max_retained_frame_bytes: 128 * 1024,
            max_retained_sample_bytes: 128 * 1024,
            decode: DecodeLimits::default(),
            wire: WireLimits::default(),
            freshness_retry_ms: 10,
        },
    )?;
    let mut runtime = Runtime::new(sources, capture, Duration::from_millis(20))?;
    let mut peers = Vec::new();
    for (reference, tal, count, delay) in [
        ("FixtureLD/LLN0$GO$events", "50", "100", "5000"),
        ("FixtureLD/LLN0$GO$others", "5000", "1000", "1000"),
    ] {
        peers.push(
            Command::new("orb")
                .args([
                    "-m",
                    "ng-iec61850-r5-lab",
                    "sudo",
                    "/home/eason/goose-live-peer",
                    "eth0",
                    "vlan_zero",
                    count,
                    reference,
                    tal,
                    delay,
                ])
                .kill_on_drop(true)
                .spawn()?,
        );
    }
    let cancel = CancellationToken::new();
    runtime
        .initialize(&cancel, TimeInstant::now() + Duration::from_secs(2))
        .await?;
    assert!(runtime
        .sources()
        .ok_or_else(|| anyhow::anyhow!("initialized source owners"))?
        .inspect()
        .all(|source| source.status == Status::Active && source.source_epoch > 0));
    let tick_cancel = cancel.clone();
    let live_host = Arc::clone(&host);
    let tick = tokio::spawn(async move {
        let deadline = Instant::now() + Duration::from_secs(2);
        let live = async {
            let mut complete_baseline = false;
            loop {
                let samples = live_host.samples()?;
                let freshness = |point| samples.iter().find(|sample| sample.point_id == point)
                    .map(|sample| sample.freshness);
                if freshness(7) == Some(Freshness::Current)
                    && freshness(8) == Some(Freshness::Current) {
                    complete_baseline = true;
                }
                if complete_baseline && freshness(7) == Some(Freshness::Stale)
                    && freshness(8) == Some(Freshness::Current) {
                    return Ok::<_, AnyhowError>(samples);
                }
                if Instant::now() >= deadline {
                    return Err(anyhow::anyhow!("native sources did not complete baseline and independent expiration before the absolute deadline"));
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        }.await;
        tick_cancel.cancel();
        live
    });
    // The graph and native capture cross a genuine owned task boundary; the
    // caller joins and recovers every owner before inspecting or closing it.
    let run_cancel = cancel.clone();
    let owner = tokio::spawn(async move {
        let result = runtime.run(&run_cancel).await;
        (runtime, result)
    });
    let live = tick.await?;
    let (mut runtime, result) = owner.await?;
    result?;
    let live = live?;
    for (point, freshness) in [(7, Freshness::Stale), (8, Freshness::Current)] {
        assert_eq!(
            live.iter()
                .find(|sample| sample.point_id == point)
                .ok_or_else(|| anyhow::anyhow!("missing live point {point}"))?
                .freshness,
            freshness
        );
    }
    for peer in &mut peers {
        assert!(time::timeout(Duration::from_secs(5), peer.wait())
            .await??
            .success());
    }
    let states = runtime
        .sources()
        .ok_or_else(|| anyhow::anyhow!("runtime source owners missing"))?
        .inspect()
        .collect::<Vec<_>>();
    assert_eq!(states[0].status, Status::Recovering);
    assert_eq!(states[1].status, Status::Recovering);
    assert!(states[1].counters.delivered > 1);
    assert!(
        runtime
            .sources()
            .ok_or_else(|| anyhow::anyhow!("runtime source owners missing"))?
            .scheduled_count()
            <= 2
    );
    let samples = host.samples()?;
    for (point, expected) in [(7, Freshness::Stale), (8, Freshness::Stale)] {
        let sample = samples
            .iter()
            .find(|sample| sample.point_id == point)
            .ok_or_else(|| anyhow::anyhow!("missing point {point}"))?;
        assert_eq!(sample.freshness, expected);
        assert_eq!(
            sample
                .source_quality
                .raw
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing quality"))?
                .bytes
                .as_ref(),
            &[0, 0x10]
        );
        assert_eq!(
            sample
                .source_time
                .ok_or_else(|| anyhow::anyhow!("missing source time"))?
                .timestamp(),
            2
        );
        assert_eq!(
            sample.protocol_time.map(|time| time.kind),
            Some(ProtocolTimeKind::DatasetStateChanged)
        );
    }
    assert!(
        samples
            .iter()
            .all(|sample| sample.freshness != Freshness::Current),
        "cancelled physical capture must withdraw every delivered Current sample before success"
    );
    runtime
        .shutdown(TimeInstant::now() + Duration::from_secs(2))
        .await?;
    opener.shutdown().await?;
    assert_eq!(registry.reserved_bytes()?, 0);
    assert_eq!(
        pending.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// A separate fixed Linux reference process publishes onto the private VM Ethernet bridge.
#[tokio::test]
#[ignore = "requires existing BPF permissions and the isolated reference VM bridge"]
async fn independent_linux_peer_preserves_complete_ethernet_vlan_and_member_values_in_bpf(
) -> AnyhowResult<()> {
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let opener = Opener::default();
    let policy = Policy {
        interface: env::var("NG_IEC61850_MACOS_CAPTURE_INTERFACE")?,
        max_frame_bytes: 9216,
        kernel_buffer_bytes: 64 * 1024,
        max_batch_frames: 64,
        max_batch_bytes: 64 * 1024,
        max_timestamp_error_us: 2_000,
    };
    let mut capture = opener
        .open(
            policy,
            &registry,
            Arc::new(NoopSouthwardTransportMeter),
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(2),
        )
        .await?;
    for (tag, expected) in [
        ("untagged", Vlan::Untagged),
        (
            "vlan_zero",
            Vlan::Tagged {
                identifier: 0,
                priority: 5,
                drop_eligible: false,
            },
        ),
        (
            "vlan_high",
            Vlan::Tagged {
                identifier: 4094,
                priority: 5,
                drop_eligible: false,
            },
        ),
    ] {
        let mut child = Command::new("orb")
            .args([
                "-m",
                "ng-iec61850-r5-lab",
                "sudo",
                "/home/eason/goose-live-peer",
                "eth0",
                tag,
                "1",
                "FixtureLD/LLN0$GO$events",
                "1000",
                "0",
            ])
            .kill_on_drop(true)
            .spawn()?;
        let mut observed = 0;
        let deadline = Instant::now() + Duration::from_secs(2);
        let cancel = CancellationToken::new();
        // Drained ends one readable native turn, not the original observation window.
        while observed == 0 {
            let batch = capture
                .read_batch(&cancel, deadline, |frame| {
                    let mut budget = DecodeBudget::new(DecodeLimits::default())
                        .map_err(|error| DriverError::CodecError(error.to_string()))?;
                    let packet = Envelope::parse(
                        frame.bytes,
                        frame.wire_len as usize,
                        WireLimits::default().max_frame_bytes,
                    )
                    .and_then(|envelope| envelope.decode(WireLimits::default(), &mut budget))
                    .map_err(|error| DriverError::CodecError(error.to_string()))?;
                    if packet.pdu.control_block_reference == "FixtureLD/LLN0$GO$events" {
                        assert_eq!(packet.ethernet.vlan, expected);
                        assert_eq!(packet.ethernet.source, [0x66, 0xf0, 0x8c, 0x41, 0x94, 0x39]);
                        assert_eq!(packet.pdu.members.len(), 4);
                        assert!(matches!(packet.pdu.members[0], Data::Boolean(true)));
                        assert!(matches!(
                            packet.pdu.members[2],
                            Data::UtcTime([0, 0, 0, 2, 0x12, 0x34, 0x56, 0x9f])
                        ));
                        observed += 1;
                    }
                    Ok(())
                })
                .await?;
            if matches!(batch.stop, Stop::Deadline | Stop::Cancelled) {
                break;
            }
        }
        assert!(child.wait().await?.success());
        assert_eq!(
            observed, 1,
            "missing independent {tag} frame on the BPF interface"
        );
    }
    capture.close()?;
    opener.shutdown().await?;
    assert_eq!(registry.reserved_bytes()?, 0);
    Ok(())
}

/// Verify the real Darwin BPF handle, quiet TAL scheduling, cancellation and return of leases.
#[tokio::test]
#[ignore = "requires an explicitly selected Ethernet BPF interface and existing BPF permissions"]
async fn native_bpf_capture_schedules_quiet_deadlines_and_retains_its_original_interface_lease(
) -> AnyhowResult<()> {
    let policy = Policy {
        interface: env::var("NG_IEC61850_MACOS_CAPTURE_INTERFACE")?,
        max_frame_bytes: 9216,
        kernel_buffer_bytes: 64 * 1024,
        max_batch_frames: 64,
        max_batch_bytes: 64 * 1024,
        max_timestamp_error_us: 2_000,
    };
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let opener = Opener::default();
    let mut capture = opener
        .open(
            policy,
            &registry,
            Arc::new(NoopSouthwardTransportMeter),
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(2),
        )
        .await?;
    capture.check_interface()?;
    assert!(registry.reserved_bytes()? > 0);
    let cancel = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_millis(30);
    loop {
        let batch = capture.read_batch(&cancel, deadline, |_| Ok(())).await?;
        if batch.stop == Stop::Deadline {
            break;
        }
        assert!(matches!(batch.stop, Stop::Drained | Stop::Budget));
    }
    cancel.cancel();
    let batch = capture
        .read_batch(&cancel, Instant::now() + Duration::from_secs(2), |_| Ok(()))
        .await?;
    assert_eq!(batch.stop, Stop::Cancelled);
    assert!(registry.reserved_bytes()? > 0);
    capture.close()?;
    opener.shutdown().await?;
    assert_eq!(registry.reserved_bytes()?, 0);
    Ok(())
}
