#![cfg(target_os = "linux")]

use ng_driver_iec61850::goose::capture::{Opener, Owner, Policy, Stop};
use ng_driver_iec61850::goose::receiver;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::transport::{ethernet::EthernetCaptureRegistry, SouthwardTransportMeter},
};
use ng_proto_iec61850::{
    asn1::{self, DecodeBudget},
    goose::{
        binding::{Binding, Declaration},
        wire::{self, EthernetHeader, Header, Vlan},
    },
    mms::{data::Data, model::Shape},
};
use std::{
    env,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

static LAB: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Default)]
struct Meter(AtomicU64);

impl SouthwardTransportMeter for Meter {
    fn add_bytes_in(&self, bytes: u64) {
        self.0.fetch_add(bytes, Ordering::Relaxed);
    }
    fn add_bytes_out(&self, _: u64) {
        panic!("GOOSE subscription must never transmit");
    }
}

fn policy() -> anyhow::Result<Policy> {
    Ok(Policy {
        interface: env::var("NG_IEC61850_GOOSE_CAPTURE_INTERFACE")?,
        max_frame_bytes: 9216,
        kernel_buffer_bytes: 1024 * 1024,
        max_batch_frames: 64,
        max_batch_bytes: 64 * 1024,
        max_timestamp_error_us: 2_000,
    })
}

fn peer(tag: &str, count: usize) -> anyhow::Result<Child> {
    Ok(Command::new(env::var("NG_IEC61850_GOOSE_PEER_BIN")?)
        .arg(env::var("NG_IEC61850_GOOSE_PEER_INTERFACE")?)
        .arg(tag)
        .arg(count.to_string())
        .arg("FixtureLD/LLN0$GO$events")
        .arg("1000")
        .arg("0")
        .kill_on_drop(true)
        .spawn()?)
}

async fn open(
    policy: Policy,
    opener: &Opener,
    registry: &Arc<EthernetCaptureRegistry>,
    meter: &Arc<Meter>,
) -> DriverResult<Owner> {
    let meter: Arc<dyn SouthwardTransportMeter> = Arc::clone(meter) as _;
    opener
        .open(
            policy,
            registry,
            meter,
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(2),
        )
        .await
}

#[tokio::test]
#[ignore = "requires the isolated Linux GOOSE lab and CAP_NET_RAW"]
async fn independent_linux_publisher_preserves_untagged_vlan_zero_and_high_tag(
) -> anyhow::Result<()> {
    let _lab = LAB.lock().await;
    let opener = Opener::default();
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let meter = Arc::new(Meter::default());
    let mut capture = open(policy()?, &opener, &registry, &meter).await?;
    let peer_interface = env::var("NG_IEC61850_GOOSE_PEER_INTERFACE")?;
    if peer_interface.is_empty()
        || peer_interface.len() >= 16
        || !peer_interface
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(anyhow::anyhow!("invalid lab peer interface"));
    }
    let peer_mac = std::fs::read_to_string(format!("/sys/class/net/{peer_interface}/address"))?;
    let peer_mac = peer_mac
        .trim()
        .split(':')
        .map(|part| u8::from_str_radix(part, 16))
        .collect::<Result<Vec<_>, _>>()?;
    let peer_mac =
        <[u8; 6]>::try_from(peer_mac).map_err(|_| anyhow::anyhow!("invalid lab peer MAC"))?;
    let member_types: Arc<[Shape]> =
        Arc::from([Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean]);
    let mut metered = 0;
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
        let binding = Binding::new(
            Declaration {
                ethernet: EthernetHeader {
                    source: peer_mac,
                    destination: [1, 12, 205, 1, 0, 1],
                    vlan: expected,
                },
                header: Header {
                    app_id: 0x1000,
                    reserved_one: 0,
                    reserved_two: 0,
                },
                control_block_reference: "FixtureLD/LLN0$GO$events".into(),
                data_set_reference: "FixtureLD/LLN0$values".into(),
                goose_id: Some("fixture-events".into()),
                configuration_revision: 42,
                pdu_flag: false,
                members: Arc::clone(&member_types),
            },
            binding_limits(),
        )?;
        let mut producer = peer(tag, 1)?;
        let mut observed = 0;
        let batch = capture
            .read_batch(
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(2),
                |frame| {
                    let mut budget =
                        DecodeBudget::new(asn1::Limits::default()).map_err(codec_error)?;
                    let packet = wire::Envelope::parse(
                        frame.bytes,
                        frame.wire_len as usize,
                        (wire::Limits::default()).max_frame_bytes,
                    )
                    .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))
                    .map_err(codec_error)?;
                    binding.match_frame(&packet).map_err(|rejection| {
                        DriverError::CodecError(format!(
                            "live GOOSE source/model mismatch: {rejection:?}"
                        ))
                    })?;
                    assert_eq!(packet.ethernet.vlan, expected);
                    assert_eq!(packet.ethernet.destination, [1, 12, 205, 1, 0, 1]);
                    assert_eq!(packet.header.app_id, 0x1000);
                    assert_eq!(
                        packet.pdu.control_block_reference,
                        "FixtureLD/LLN0$GO$events"
                    );
                    assert_eq!(packet.pdu.data_set_reference, "FixtureLD/LLN0$values");
                    assert_eq!(packet.pdu.configuration_revision, 42);
                    assert_eq!(packet.pdu.members.len(), 4);
                    assert!(matches!(packet.pdu.members[0], Data::Boolean(true)));
                    assert!(matches!(packet.pdu.members[3], Data::Boolean(true)));
                    let Data::BitString(quality) = &packet.pdu.members[1] else {
                        return Err(DriverError::CodecError(
                            "publisher Quality type changed".into(),
                        ));
                    };
                    let quality = quality.as_bits().map_err(codec_error)?;
                    assert_eq!(quality.bytes(), &[0, 0x10]);
                    assert_eq!(quality.unused_bits(), 3);
                    assert_eq!(
                        packet.pdu.members[2],
                        Data::UtcTime([0, 0, 0, 2, 0x12, 0x34, 0x56, 0x9f])
                    );
                    assert!((0..1_000_000).contains(&frame.kernel_microseconds));
                    observed += 1;
                    Ok(())
                },
            )
            .await?;
        assert_eq!(observed, 1);
        assert_eq!(batch.truncated_frames, 0);
        assert_ne!(batch.stop, Stop::Deadline);
        metered += batch.bytes as u64;
        assert!(producer.wait().await?.success());
    }
    assert_eq!(meter.0.load(Ordering::Relaxed), metered);
    capture.check_interface()?;
    capture.close()?;
    opener.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the isolated Linux GOOSE lab and CAP_NET_RAW"]
async fn quiet_capture_schedules_deadline_and_cancellation() -> anyhow::Result<()> {
    let _lab = LAB.lock().await;
    let opener = Opener::default();
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let mut capture = open(policy()?, &opener, &registry, &Arc::new(Meter::default())).await?;
    let cancel = CancellationToken::new();
    let started = Instant::now();
    let batch = capture
        .read_batch(&cancel, started + Duration::from_millis(20), |_| {
            panic!("quiet lab must not receive GOOSE")
        })
        .await?;
    assert_eq!(batch.stop, Stop::Deadline);
    assert_eq!(batch.frames, 0);
    assert!(started.elapsed() < Duration::from_secs(1));
    let signal = cancel.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        signal.cancel();
    });
    let started = Instant::now();
    let batch = capture
        .read_batch(&cancel, started + Duration::from_secs(10), |_| {
            panic!("quiet lab must not receive GOOSE")
        })
        .await?;
    canceller.await?;
    assert_eq!(batch.stop, Stop::Cancelled);
    assert_eq!(batch.frames, 0);
    assert!(started.elapsed() < Duration::from_secs(1));
    capture.close()?;
    opener.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the isolated Linux GOOSE lab and CAP_NET_RAW"]
async fn truncated_native_frames_are_metered_and_never_delivered() -> anyhow::Result<()> {
    let _lab = LAB.lock().await;
    let opener = Opener::default();
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let meter = Arc::new(Meter::default());
    let mut limits = policy()?;
    limits.max_frame_bytes = 60;
    let mut capture = open(limits, &opener, &registry, &meter).await?;
    let mut producer = peer("vlan_zero", 1)?;
    let batch = capture
        .read_batch(
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(2),
            |_| panic!("truncated input cannot enter the model"),
        )
        .await?;
    assert_eq!(batch.frames, 1);
    assert_eq!(batch.truncated_frames, 1);
    assert_eq!(batch.bytes, 60);
    assert_eq!(meter.0.load(Ordering::Relaxed), 60);
    assert!(producer.wait().await?.success());
    capture.close()?;
    opener.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the isolated Linux GOOSE lab and CAP_NET_RAW"]
async fn flood_batches_preserve_work_bounds_and_runtime_timer_progress() -> anyhow::Result<()> {
    let _lab = LAB.lock().await;
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    for bytes_dominate in [false, true] {
        let opener = Opener::default();
        let mut limits = policy()?;
        if bytes_dominate {
            limits.max_batch_frames = 4096;
            limits.max_batch_bytes = limits.max_frame_bytes;
        }
        let mut capture = open(
            limits.clone(),
            &opener,
            &registry,
            &Arc::new(Meter::default()),
        )
        .await?;
        let mut producer = peer("untagged", 100_000)?;
        let cancel = CancellationToken::new();
        let signal = cancel.clone();
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            signal.cancel();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut frames = 0;
        let mut budget_turns = 0;
        loop {
            let batch = capture.read_batch(&cancel, deadline, |_| Ok(())).await?;
            assert!(batch.frames <= limits.max_batch_frames);
            assert!(batch.bytes <= limits.max_batch_bytes);
            if bytes_dominate {
                assert!(batch.frames <= 1);
            }
            frames += batch.frames;
            budget_turns += usize::from(batch.stop == Stop::Budget);
            if batch.stop == Stop::Cancelled {
                break;
            }
            assert_ne!(
                batch.stop,
                Stop::Deadline,
                "runtime timer was starved by capture readiness"
            );
        }
        canceller.await?;
        assert!(frames > 0);
        assert!(budget_turns > 0);
        if producer.try_wait()?.is_none() {
            producer.start_kill()?;
        }
        producer.wait().await?;
        capture.close()?;
        opener.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires the isolated Linux GOOSE lab and CAP_NET_RAW"]
async fn physical_lease_is_exclusive_until_native_close_and_loopback_is_denied(
) -> anyhow::Result<()> {
    let _lab = LAB.lock().await;
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let first = Opener::default();
    let second = Opener::default();
    let meter = Arc::new(Meter::default());
    let capture = open(policy()?, &first, &registry, &meter).await?;
    assert!(matches!(
        open(policy()?, &second, &registry, &meter).await,
        Err(DriverError::ResourceExhausted { .. })
    ));
    capture.close()?;
    let capture = open(policy()?, &second, &registry, &meter).await?;
    capture.close()?;
    let mut loopback = policy()?;
    loopback.interface = "lo".into();
    assert!(matches!(
        open(loopback, &first, &registry, &meter).await,
        Err(DriverError::ConfigurationError(_))
    ));
    // An unsuccessful native activation cannot poison the next real interface open.
    open(policy()?, &first, &registry, &meter).await?.close()?;
    first.shutdown().await?;
    second.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the isolated Linux GOOSE lab and CAP_NET_RAW"]
async fn restored_header_rejects_other_ethertypes_provider_tags_and_double_tags(
) -> anyhow::Result<()> {
    let _lab = LAB.lock().await;
    let opener = Opener::default();
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let meter = Arc::new(Meter::default());
    let mut capture = open(policy()?, &opener, &registry, &meter).await?;
    let mut sender =
        pcap::Capture::from_device(env::var("NG_IEC61850_GOOSE_PEER_INTERFACE")?.as_str())?
            .open()?;
    for header in [
        &[0x88, 0xba][..],
        &[0x88, 0xa8, 0, 0, 0x88, 0xb8],
        &[0x81, 0, 0, 0, 0x81, 0, 0, 0, 0x88, 0xb8],
    ] {
        let mut frame = vec![0u8; 64];
        frame[..6].copy_from_slice(&[1, 12, 205, 1, 0, 1]);
        frame[6..12].copy_from_slice(&[2, 17, 34, 51, 68, 85]);
        frame[12..12 + header.len()].copy_from_slice(header);
        sender.sendpacket(frame)?;
    }
    drop(sender);
    let batch = capture
        .read_batch(
            &CancellationToken::new(),
            Instant::now() + Duration::from_millis(20),
            |_| panic!("unrelated or unsupported Ethernet tag admitted"),
        )
        .await?;
    assert_eq!(batch.frames, batch.filtered_frames);
    assert_eq!(batch.truncated_frames, 0);
    assert_eq!(meter.0.load(Ordering::Relaxed), batch.bytes as u64);
    capture.close()?;
    opener.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the isolated Linux GOOSE lab and CAP_NET_RAW"]
async fn repeated_native_close_returns_file_descriptors_and_releases_the_interface(
) -> anyhow::Result<()> {
    let _lab = LAB.lock().await;
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let opener = Opener::default();
    let meter = Arc::new(Meter::default());
    let descriptors = std::fs::read_dir("/proc/self/fd")?.count();
    for _ in 0..16 {
        let capture = open(policy()?, &opener, &registry, &meter).await?;
        assert!(std::fs::read_dir("/proc/self/fd")?.count() > descriptors);
        capture.close()?;
        assert_eq!(std::fs::read_dir("/proc/self/fd")?.count(), descriptors);
    }
    opener.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the isolated Linux GOOSE lab and CAP_NET_RAW"]
async fn flood_capture_returns_for_a_tal_deadline_without_a_quiet_gap() -> anyhow::Result<()> {
    let _lab = LAB.lock().await;
    let opener = Opener::default();
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let mut limits = policy()?;
    limits.max_batch_frames = 8;
    let mut capture = open(limits, &opener, &registry, &Arc::new(Meter::default())).await?;
    let mut producer = peer("untagged", 100_000)?;
    let cancel = CancellationToken::new();
    let started = Instant::now();
    let deadline = started + Duration::from_millis(50);
    let mut frames = 0;
    let mut budget_turns = 0;
    loop {
        let batch = capture.read_batch(&cancel, deadline, |_| Ok(())).await?;
        assert!(batch.frames <= 8);
        frames += batch.frames;
        budget_turns += usize::from(batch.stop == Stop::Budget);
        if batch.stop == Stop::Deadline {
            break;
        }
    }
    assert!(frames > 0);
    assert!(budget_turns > 0);
    assert!(started.elapsed() < Duration::from_secs(1));
    if producer.try_wait()?.is_none() {
        producer.start_kill()?;
    }
    producer.wait().await?;
    capture.close()?;
    opener.shutdown().await?;
    Ok(())
}

fn codec_error(error: impl std::fmt::Display) -> DriverError {
    DriverError::CodecError(error.to_string())
}

/// Actual Linux/reference-capture input passes through the same driver sample adapter as Core.
#[tokio::test]
#[ignore = "requires the isolated Linux GOOSE lab and CAP_NET_RAW"]
async fn independent_linux_capture_projects_complete_owned_samples_and_expires_without_new_frames(
) -> anyhow::Result<()> {
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::{
        ingress::{IngressGeneration, SampleIngress},
        sample::Freshness,
        southward::{RuntimeDevice, RuntimePoint},
    };
    use ng_proto_iec61850::{
        asn1::retention::{Limits as RetentionLimits, Pool},
        goose::{
            source::{Policy as SourcePolicy, Status},
            supervision::Policy as TimingPolicy,
        },
    };
    use receiver_fixture::{Device, Host, Point};
    let _lab = LAB.lock().await;
    let opener = Opener::default();
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let meter = Arc::new(Meter::default());
    let mut capture = open(policy()?, &opener, &registry, &meter).await?;
    let peer_interface = env::var("NG_IEC61850_GOOSE_PEER_INTERFACE")?;
    if peer_interface.is_empty()
        || peer_interface.len() >= 16
        || !peer_interface
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(anyhow::anyhow!("invalid lab peer interface"));
    }
    let mac = std::fs::read_to_string(format!("/sys/class/net/{peer_interface}/address"))?;
    let source_mac: [u8; 6] = mac
        .trim()
        .split(':')
        .map(|part| u8::from_str_radix(part, 16))
        .collect::<Result<Vec<_>, _>>()?
        .try_into()
        .map_err(|_| anyhow::anyhow!("bad peer MAC"))?;
    let members: Arc<[Shape]> =
        Arc::from([Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean]);
    let device: Arc<dyn RuntimeDevice> = Arc::new(Device);
    let points = [(7, 0), (8, 3)]
        .into_iter()
        .map(|(id, member_index)| receiver::PointBinding {
            device: Arc::clone(&device),
            point: Arc::new(Point {
                id,
                key: format!("point-{id}"),
                transform: ng_gateway_sdk::transform::Transform::default(),
            }) as Arc<dyn RuntimePoint>,
            value: receiver::Field {
                member_index,
                path: Vec::new(),
            },
            quality: Some(receiver::Field {
                member_index: 1,
                path: Vec::new(),
            }),
            time: Some(receiver::Field {
                member_index: 2,
                path: Vec::new(),
            }),
        })
        .collect();
    let model = receiver::Input {
        declaration: Declaration {
            ethernet: EthernetHeader {
                source: source_mac,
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
            control_block_reference: "FixtureLD/LLN0$GO$events".into(),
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
        points,
        limits: receiver::Limits {
            max_points: 2,
            max_devices: 1,
            max_model_bytes: 16 * 1024,
            max_type_depth: 64,
            max_type_nodes: 65_536,
            max_output_bytes: 16 * 1024,
        },
    };
    let pool = Pool::new(128 * 1024)?;
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(64 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let host = Arc::new(Host::default());
    let mut source = receiver::Source::new(
        model,
        receiver::Context {
            channel_id: 1,
            source_index: 0,
            source_id: Arc::from("live-driver-fixture"),
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            clock_origin: capture.clock_origin(),
            ingress: Arc::clone(&host) as Arc<dyn SampleIngress>,
            retained_frames: Arc::clone(&pool),
            pending_samples: budget.clone(),
            ethernet: Arc::clone(&registry),
        },
    )?;
    let cancel = CancellationToken::new();
    let mut producer = peer("vlan_zero", 2)?;
    let mut received = 0;
    let mut output_charge = 0;
    let mut blocked = None;
    let mut frame_charge = 0;
    let batch = capture
        .read_batch(&cancel, Instant::now() + Duration::from_secs(2), |frame| {
            let mut decode = DecodeBudget::new(asn1::Limits::default()).map_err(codec_error)?;
            let packet = wire::Envelope::parse(
                frame.bytes,
                frame.wire_len as usize,
                (wire::Limits::default()).max_frame_bytes,
            )
            .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut decode))
            .map_err(codec_error)?;
            let outcome = source.receive(packet, frame.reception)?;
            if matches!(outcome, receiver::Outcome::Delivered(_)) {
                received += 1;
                if received == 1 {
                    output_charge = budget.used_bytes();
                    frame_charge = pool.used_bytes();
                    blocked = budget.reserve(budget.limit() - output_charge);
                    if blocked.is_none() {
                        return Err(codec_error("failed to retain exact live sample budget"));
                    }
                }
            }
            Ok(())
        })
        .await?;
    assert!(producer.wait().await?.success());
    assert_eq!(received, 2);
    assert_eq!(source.status(), Status::Active);
    assert_eq!(pool.used_bytes(), frame_charge);
    assert_eq!(budget.used_bytes(), budget.limit());
    assert!(batch.bytes > 0);
    assert_eq!(meter.0.load(Ordering::Relaxed), batch.bytes as u64);
    for sample in host.samples()? {
        assert_eq!(sample.freshness, Freshness::Current);
        assert_eq!(
            sample
                .source_quality
                .raw
                .ok_or_else(|| anyhow::anyhow!("quality missing"))?
                .bytes
                .as_ref(),
            &[0, 0x10]
        );
        assert_eq!(
            sample
                .source_time
                .ok_or_else(|| anyhow::anyhow!("member source time missing"))?
                .timestamp(),
            2
        );
        assert_eq!(
            sample.protocol_time.map(|time| time.kind),
            Some(ng_gateway_sdk::sample::time::ProtocolTimeKind::DatasetStateChanged)
        );
        let quality = sample
            .time_quality
            .ok_or_else(|| anyhow::anyhow!("clock quality missing"))?;
        assert_eq!(quality.leap_seconds_known, Some(true));
        assert_eq!(quality.accuracy, Some(31));
    }
    tokio::time::sleep_until(
        source
            .next_deadline()?
            .ok_or_else(|| anyhow::anyhow!("deadline missing"))?
            .into(),
    )
    .await;
    source.advance(std::time::Instant::now(), chrono::Utc::now())?;
    assert_eq!(source.status(), Status::Expired);
    assert!(host
        .samples()?
        .iter()
        .all(|sample| sample.freshness == Freshness::Stale
            && sample.value.is_some()
            && sample.source_time.is_some()));
    drop(blocked);
    assert_eq!(budget.used_bytes(), output_charge);
    drop(source);
    assert_eq!(pool.used_bytes(), 0);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    capture.close()?;
    opener.shutdown().await?;
    Ok(())
}

/// One native loop owns both sources and still expires the quiet peer during active input.
#[tokio::test]
#[ignore = "requires the isolated Linux GOOSE lab and CAP_NET_RAW"]
async fn independent_publishers_drive_one_retained_runtime_with_isolated_source_deadlines(
) -> anyhow::Result<()> {
    use ng_driver_iec61850::goose::{group, runtime::Runtime};
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::{
        ingress::{IngressGeneration, SampleIngress},
        southward::{RuntimeDevice, RuntimePoint},
    };
    use ng_proto_iec61850::{
        asn1::retention::Limits as RetentionLimits,
        goose::{
            source::{Policy as SourcePolicy, Status},
            supervision::Policy as TimingPolicy,
        },
    };
    use receiver_fixture::{Device, Host, Point};
    let _lab = LAB.lock().await;
    let registry = EthernetCaptureRegistry::new(1, 16 * 1024 * 1024)?;
    let opener = Opener::default();
    let meter = Arc::new(Meter::default());
    let capture = open(policy()?, &opener, &registry, &meter).await?;
    let peer_interface = env::var("NG_IEC61850_GOOSE_PEER_INTERFACE")?;
    if peer_interface.is_empty()
        || peer_interface.len() >= 16
        || !peer_interface
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(anyhow::anyhow!("invalid peer interface"));
    }
    let mac = std::fs::read_to_string(format!("/sys/class/net/{peer_interface}/address"))?;
    let source_mac: [u8; 6] = mac
        .trim()
        .split(':')
        .map(|part| u8::from_str_radix(part, 16))
        .collect::<Result<Vec<_>, _>>()?
        .try_into()
        .map_err(|_| anyhow::anyhow!("bad peer MAC"))?;
    let members: Arc<[Shape]> =
        Arc::from([Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean]);
    let device: Arc<dyn RuntimeDevice> = Arc::new(Device);
    let mut inputs = Vec::new();
    for (id, point_id, reference) in [
        ("quiet", 7, "FixtureLD/LLN0$GO$events"),
        ("busy", 8, "FixtureLD/LLN0$GO$others"),
    ] {
        let point: Arc<dyn RuntimePoint> = Arc::new(Point {
            id: point_id,
            key: format!("point-{point_id}"),
            transform: ng_gateway_sdk::transform::Transform::default(),
        });
        inputs.push(group::Input {
            id: Arc::from(id),
            model: receiver::Input {
                declaration: Declaration {
                    ethernet: EthernetHeader {
                        source: source_mac,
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
                points: vec![receiver::PointBinding {
                    device: Arc::clone(&device),
                    point,
                    value: receiver::Field {
                        member_index: 0,
                        path: Vec::new(),
                    },
                    quality: Some(receiver::Field {
                        member_index: 1,
                        path: Vec::new(),
                    }),
                    time: Some(receiver::Field {
                        member_index: 2,
                        path: Vec::new(),
                    }),
                }],
                limits: receiver::Limits {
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
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(128 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let host = Arc::new(Host::default());
    let sources = group::Sources::new(
        inputs,
        group::Context {
            channel_id: 1,
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            clock_origin: capture.clock_origin(),
            ingress: Arc::clone(&host) as Arc<dyn SampleIngress>,
            pending_samples: budget.clone(),
            ethernet: Arc::clone(&registry),
        },
        group::Limits {
            max_sources: 2,
            max_points: 2,
            max_model_bytes: 128 * 1024,
            max_retained_frame_bytes: 128 * 1024,
            max_retained_sample_bytes: 128 * 1024,
            decode: asn1::Limits::default(),
            wire: wire::Limits::default(),
            freshness_retry_ms: 10,
        },
    )?;
    let mut runtime = Runtime::new(sources, capture, Duration::from_millis(20))?;
    let mut producers = Vec::new();
    for (reference, tal, count, delay) in [
        ("FixtureLD/LLN0$GO$events", "50", "1", "0"),
        ("FixtureLD/LLN0$GO$others", "5000", "10000", "1000"),
    ] {
        producers.push(
            Command::new(env::var("NG_IEC61850_GOOSE_PEER_BIN")?)
                .arg(&peer_interface)
                .arg("vlan_zero")
                .arg(count)
                .arg(reference)
                .arg(tal)
                .arg(delay)
                .kill_on_drop(true)
                .spawn()?,
        );
    }
    let cancel = CancellationToken::new();
    runtime
        .initialize(&cancel, std::time::Instant::now() + Duration::from_secs(2))
        .await?;
    assert!(runtime
        .sources()
        .ok_or_else(|| anyhow::anyhow!("initialized source owners"))?
        .inspect()
        .all(
            |source| source.status == ng_proto_iec61850::goose::source::Status::Active
                && source.source_epoch > 0
        ));
    let timer_cancel = cancel.clone();
    let live_host = Arc::clone(&host);
    let timer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let live = live_host.samples();
        timer_cancel.cancel();
        live
    });
    runtime.run(&cancel).await?;
    let live = timer.await??;
    for (point, freshness) in [
        (7, ng_gateway_sdk::sample::Freshness::Stale),
        (8, ng_gateway_sdk::sample::Freshness::Current),
    ] {
        assert_eq!(
            live.iter()
                .find(|sample| sample.point_id == point)
                .ok_or_else(|| anyhow::anyhow!("missing live point {point}"))?
                .freshness,
            freshness
        );
    }
    for producer in &mut producers {
        if producer.try_wait()?.is_none() {
            producer.start_kill()?;
        }
        producer.wait().await?;
    }
    let states = runtime
        .sources()
        .ok_or_else(|| anyhow::anyhow!("runtime source owners missing"))?
        .inspect()
        .collect::<Vec<_>>();
    assert_eq!(states[0].status, Status::Recovering);
    assert_eq!(states[1].status, Status::Recovering);
    assert!(states[1].counters.delivered > 1);
    assert_eq!(states[1].source_epoch, 1);
    assert!(
        runtime
            .sources()
            .ok_or_else(|| anyhow::anyhow!("runtime source owners missing"))?
            .scheduled_count()
            <= 2
    );
    let samples = host.samples()?;
    assert_eq!(
        samples
            .iter()
            .find(|sample| sample.point_id == 7)
            .ok_or_else(|| anyhow::anyhow!("quiet point"))?
            .freshness,
        ng_gateway_sdk::sample::Freshness::Stale
    );
    assert_eq!(
        samples
            .iter()
            .find(|sample| sample.point_id == 8)
            .ok_or_else(|| anyhow::anyhow!("busy point"))?
            .freshness,
        ng_gateway_sdk::sample::Freshness::Stale
    );
    assert!(meter.0.load(Ordering::Relaxed) > 0);
    assert!(registry.reserved_bytes()? > 0);
    runtime
        .shutdown(std::time::Instant::now() + Duration::from_secs(2))
        .await?;
    opener.shutdown().await?;
    assert_eq!(registry.reserved_bytes()?, 0);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// This test sink records exact adapter outputs; genuine Core acceptance has separate cases.
#[path = "common/goose_receiver_fixture.rs"]
mod receiver_fixture;

/// Explicit test catalog policy, independent of frame and retention allowances.
fn binding_limits() -> ng_proto_iec61850::goose::binding::Limits {
    ng_proto_iec61850::goose::binding::Limits {
        max_depth: 64,
        max_nodes: 65_536,
        max_bytes: 8 * 1024 * 1024,
    }
}
