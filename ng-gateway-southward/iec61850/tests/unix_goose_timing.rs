#![cfg(any(target_os = "linux", target_os = "macos"))]

use crate::receiver_fixture::{Host, Point};
use anyhow::Result as AnyhowResult;
use group::{Context, Limits, Sources};
use ng_driver_iec61850::goose::{
    capture::{Opener, Policy},
    group::{self, Input},
    receiver::{Field, Input as ReceiverInput, Limits as ReceiverLimits, PointBinding},
    runtime::Runtime,
};
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    sample::Freshness,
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
    asn1::{retention::Limits as RetentionLimits, Limits as DecodeLimits},
    goose::{
        binding::Declaration,
        source::Policy as SourcePolicy,
        supervision::Policy as TimingPolicy,
        wire::{EthernetHeader, Header, Limits as WireLimits, Vlan},
    },
    mms::model::Shape,
};
#[cfg(target_os = "linux")]
use std::fs;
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

/// A genuine queued native packet keeps its original source window after reader suspension.
#[tokio::test]
#[ignore = "requires the isolated Linux raw capture or macOS BPF/reference VM lab"]
async fn delayed_native_frame_cannot_establish_a_new_current_window() -> AnyhowResult<()> {
    #[cfg(target_os = "linux")]
    let (interface, peer_interface, peer_binary) = (
        env::var("NG_IEC61850_GOOSE_CAPTURE_INTERFACE")?,
        env::var("NG_IEC61850_GOOSE_PEER_INTERFACE")?,
        env::var("NG_IEC61850_GOOSE_PEER_BIN")?,
    );
    #[cfg(target_os = "macos")]
    let (interface, peer_interface, peer_binary) = (
        env::var("NG_IEC61850_MACOS_CAPTURE_INTERFACE")?,
        "eth0".to_owned(),
        "/home/eason/goose-live-peer".to_owned(),
    );
    if peer_interface.is_empty()
        || !peer_interface
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(anyhow::anyhow!("invalid isolated peer interface"));
    }
    #[cfg(target_os = "linux")]
    let mac = fs::read_to_string(format!("/sys/class/net/{peer_interface}/address"))?;
    #[cfg(target_os = "macos")]
    let mac = {
        let output = Command::new("orb")
            .args([
                "-m",
                "ng-iec61850-r5-lab",
                "cat",
                "/sys/class/net/eth0/address",
            ])
            .output()
            .await?;
        if !output.status.success() {
            return Err(anyhow::anyhow!("reference peer MAC query failed"));
        }
        String::from_utf8(output.stdout)?
    };
    let bytes = mac
        .trim()
        .split(':')
        .map(|part| u8::from_str_radix(part, 16))
        .collect::<Result<Vec<_>, _>>()?;
    let source_mac: [u8; 6] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid reference source MAC"))?;
    let registry = EthernetCaptureRegistry::new(1, 16 * 1024 * 1024)?;
    let opener = Opener::default();
    let capture = opener
        .open(
            Policy {
                interface,
                max_frame_bytes: 9216,
                kernel_buffer_bytes: 64 * 1024,
                max_batch_frames: 64,
                max_batch_bytes: 64 * 1024,
                max_timestamp_error_us: 2_000,
            },
            &registry,
            Arc::new(NoopSouthwardTransportMeter),
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(2),
        )
        .await?;
    let clock_origin = capture.clock_origin();
    let members: Arc<[Shape]> =
        Arc::from([Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean]);
    let host = Arc::new(Host::default());
    let pending = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(128 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let device: Arc<dyn RuntimeDevice> = Arc::new(receiver_fixture::Device);
    let point: Arc<dyn RuntimePoint> = Arc::new(Point {
        id: 7,
        key: "aged-source".to_owned(),
        transform: Transform::default(),
    });
    let sources = Sources::new(
        vec![Input {
            id: Arc::from("aged-source"),
            model: ReceiverInput {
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
                    control_block_reference: "FixtureLD/LLN0$GO$aged".into(),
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
                    device,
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
                limits: ReceiverLimits {
                    max_points: 1,
                    max_devices: 1,
                    max_model_bytes: 16 * 1024,
                    max_type_depth: 64,
                    max_type_nodes: 65_536,
                    max_output_bytes: 16 * 1024,
                },
            }
            .into(),
        }],
        Context {
            channel_id: 1,
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            clock_origin,
            ingress: Arc::clone(&host) as Arc<dyn SampleIngress>,
            pending_samples: pending.clone(),
            ethernet: Arc::clone(&registry),
        },
        Limits {
            max_sources: 1,
            max_points: 1,
            max_model_bytes: 64 * 1024,
            max_retained_frame_bytes: 128 * 1024,
            max_retained_sample_bytes: 128 * 1024,
            decode: DecodeLimits::default(),
            wire: WireLimits::default(),
            freshness_retry_ms: 10,
        },
    )?;
    let mut runtime = Runtime::new(sources, capture, Duration::from_millis(10))?;
    #[cfg(target_os = "linux")]
    let mut publisher = Command::new(peer_binary);
    #[cfg(target_os = "macos")]
    let mut publisher = {
        let mut command = Command::new("orb");
        command.args(["-m", "ng-iec61850-r5-lab", "sudo", &peer_binary]);
        command
    };
    let status = time::timeout(
        Duration::from_secs(5),
        publisher
            .args([
                &peer_interface,
                "vlan_zero",
                "1",
                "FixtureLD/LLN0$GO$aged",
                "50",
                "0",
            ])
            .status(),
    )
    .await??;
    if !status.success() {
        return Err(anyhow::anyhow!("bounded reference publisher failed"));
    }
    // No reader has run: this delay is native capture backlog, not a protocol-only clock mock.
    time::sleep(Duration::from_millis(150)).await;
    let cancel = CancellationToken::new();
    let tick_cancel = cancel.clone();
    let tick = tokio::spawn(async move {
        time::sleep(Duration::from_millis(20)).await;
        tick_cancel.cancel();
    });
    assert!(matches!(
        runtime
            .initialize(&cancel, TimeInstant::now() + Duration::from_secs(1))
            .await,
        Err(DriverError::ServiceUnavailable)
    ));
    tick.await?;
    let inspection = runtime
        .sources()
        .ok_or_else(|| anyhow::anyhow!("runtime source owners missing"))?
        .inspect()
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing source inspection"))?;
    let processed = inspection.counters.delivered
        + inspection.counters.ignored
        + inspection.counters.failures
        + inspection.counters.probing;
    let samples = host.samples()?;
    runtime
        .shutdown(TimeInstant::now() + Duration::from_secs(2))
        .await?;
    opener.shutdown().await?;
    assert_eq!(registry.reserved_bytes()?, 0);
    assert_eq!(
        pending.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(
        processed > 0,
        "the genuine queued source frame must be examined"
    );
    assert!(
        samples
            .iter()
            .all(|sample| sample.freshness != Freshness::Current),
        "a frame retained beyond its original TAL cannot acquire Current at dequeue"
    );
    Ok(())
}
