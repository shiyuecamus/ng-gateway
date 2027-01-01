#![cfg(any(target_os = "linux", target_os = "macos"))]
//! Real native-owner shutdown obligations; peer conformance is tested separately.

use crate::fixture::{Host, Point};
use anyhow::Result as AnyhowResult;
use group::{Context, Input, Limits, Sources};
use ng_driver_iec61850::goose::{
    capture::{Opener, Policy},
    group, receiver,
    runtime::Runtime,
};
use ng_gateway_models::generation::{ConfigEpoch, SessionEpoch};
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
use receiver::{Field, Input as ReceiverInput, Limits as ReceiverLimits, PointBinding};
use tokio::time::{self, Instant as TimeInstant};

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
use std::{
    env,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[path = "common/goose_receiver.rs"]
mod fixture;
const MEMBERS: [Shape; 1] = [Shape::Boolean];

/// An empty admitted source still owns its type/frame/sample/native reservations.
async fn runtime(
    registry: &Arc<EthernetCaptureRegistry>,
    host: &Arc<Host>,
    budget: &ByteBudget,
    opener: &Opener,
) -> AnyhowResult<Runtime> {
    #[cfg(target_os = "linux")]
    let interface = env::var("NG_IEC61850_GOOSE_CAPTURE_INTERFACE")?;
    #[cfg(target_os = "macos")]
    let interface = env::var("NG_IEC61850_MACOS_CAPTURE_INTERFACE")?;
    let capture = opener
        .open(
            Policy {
                interface,
                max_frame_bytes: 9216,
                kernel_buffer_bytes: 64 * 1024,
                max_batch_frames: 64,
                max_batch_bytes: 64 * 1024,
                max_timestamp_error_us: 2000,
            },
            registry,
            Arc::new(NoopSouthwardTransportMeter),
            &CancellationToken::new(),
            TimeInstant::now() + Duration::from_secs(2),
        )
        .await?;
    let device: Arc<dyn RuntimeDevice> = Arc::new(fixture::Device);
    let point: Arc<dyn RuntimePoint> = Arc::new(Point {
        id: 7,
        key: "stop".into(),
        transform: Transform::default(),
    });
    let sources = Sources::new(
        vec![Input {
            id: Arc::from("shutdown-source"),
            model: ReceiverInput {
                declaration: Declaration {
                    ethernet: EthernetHeader {
                        source: [2, 0, 0, 0, 0, 1],
                        destination: [1, 12, 205, 1, 0, 1],
                        vlan: Vlan::Untagged,
                    },
                    header: Header {
                        app_id: 0x1000,
                        reserved_one: 0,
                        reserved_two: 0,
                    },
                    control_block_reference: "FixtureLD/LLN0$GO$stop".into(),
                    data_set_reference: "FixtureLD/LLN0$values".into(),
                    goose_id: Some("fixture-stop".into()),
                    configuration_revision: 42,
                    pdu_flag: false,
                    members: MEMBERS.into(),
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
                    quality: None,
                    time: None,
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
            clock_origin: capture.clock_origin(),
            ingress: Arc::clone(host) as Arc<dyn SampleIngress>,
            pending_samples: budget.clone(),
            ethernet: Arc::clone(registry),
        },
        Limits {
            max_sources: 1,
            max_points: 1,
            max_model_bytes: 64 * 1024,
            max_retained_frame_bytes: 64 * 1024,
            max_retained_sample_bytes: 64 * 1024,
            decode: DecodeLimits::default(),
            wire: WireLimits::default(),
            freshness_retry_ms: 10,
        },
    )?;
    Ok(Runtime::new(sources, capture, Duration::from_millis(10))?)
}

/// A dropped shutdown waiter cannot detach or release unresolved physical/model owners.
#[tokio::test]
#[ignore = "requires real Ethernet capture permissions and an isolated interface"]
async fn native_shutdown_waiter_drop_retains_all_owners_until_confirmed_generation_withdrawal(
) -> AnyhowResult<()> {
    let registry = EthernetCaptureRegistry::new(1, 4 * 1024 * 1024)?;
    let host = Arc::new(Host::default());
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(128 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let opener = Opener::default();
    let mut runtime = runtime(&registry, &host, &budget, &opener).await?;
    host.retirement_refused.store(true, Ordering::Release);
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        runtime
            .initialize(&cancel, Instant::now() + Duration::from_secs(1))
            .await,
        Err(DriverError::ShutdownIncomplete { .. })
    ));
    assert!(
        host.samples()?.is_empty(),
        "an empty cancelled source cannot manufacture a baseline"
    );
    let reserved = registry.reserved_bytes()?;
    assert!(reserved > 0 && runtime.sources().is_some());
    let deadline = Instant::now() + Duration::from_secs(2);
    assert!(
        time::timeout(Duration::from_millis(25), runtime.shutdown(deadline))
            .await
            .is_err()
    );
    assert_eq!(registry.reserved_bytes()?, reserved);
    assert!(runtime.sources().is_some());
    host.retirement_refused.store(false, Ordering::Release);
    runtime.shutdown(deadline).await?;
    assert!(runtime.sources().is_none());
    assert_eq!(registry.reserved_bytes()?, 0);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(runtime.run(&CancellationToken::new()).await.is_err());
    opener.shutdown().await?;
    Ok(())
}

/// A vanished initializer cannot renew the same capture's original warm-up deadline.
#[tokio::test]
#[ignore = "requires real Ethernet capture permissions and an isolated interface"]
async fn native_initialization_waiter_drop_keeps_the_original_deadline_and_never_fakes_readiness(
) -> AnyhowResult<()> {
    let registry = EthernetCaptureRegistry::new(1, 4 * 1024 * 1024)?;
    let host = Arc::new(Host::default());
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(128 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let opener = Opener::default();
    let mut runtime = runtime(&registry, &host, &budget, &opener).await?;
    assert!(runtime.run(&CancellationToken::new()).await.is_err());
    let original = Instant::now() + Duration::from_millis(100);
    let cancelled = CancellationToken::new();
    assert!(time::timeout(
        Duration::from_millis(20),
        runtime.initialize(&cancelled, original)
    )
    .await
    .is_err());
    let resumed = Instant::now();
    assert!(matches!(
        runtime
            .initialize(&cancelled, Instant::now() + Duration::from_secs(5))
            .await,
        Err(DriverError::Timeout(_))
    ));
    assert!(resumed.elapsed() < Duration::from_millis(200));
    assert!(host.samples()?.is_empty());
    assert!(runtime.run(&cancelled).await.is_err());
    assert!(registry.reserved_bytes()? > 0);
    runtime
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await?;
    opener.shutdown().await?;
    assert_eq!(registry.reserved_bytes()?, 0);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// A later caller cannot extend an expired original stop budget or claim resource release.
#[tokio::test]
#[ignore = "requires real Ethernet capture permissions and an isolated interface"]
async fn native_shutdown_deadline_is_absolute_and_unconfirmed_owners_remain_retained(
) -> AnyhowResult<()> {
    let registry = EthernetCaptureRegistry::new(1, 4 * 1024 * 1024)?;
    let host = Arc::new(Host::default());
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(128 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let opener = Opener::default();
    let mut runtime = runtime(&registry, &host, &budget, &opener).await?;
    host.retirement_refused.store(true, Ordering::Release);
    let deadline = Instant::now() + Duration::from_millis(30);
    assert!(matches!(
        runtime.shutdown(deadline).await,
        Err(DriverError::ShutdownIncomplete { .. })
    ));
    let reserved = registry.reserved_bytes()?;
    assert!(reserved > 0 && runtime.sources().is_some());
    host.retirement_refused.store(false, Ordering::Release);
    assert!(matches!(
        runtime
            .shutdown(Instant::now() + Duration::from_secs(2))
            .await,
        Err(DriverError::ShutdownIncomplete { .. })
    ));
    assert_eq!(registry.reserved_bytes()?, reserved);
    assert!(runtime.sources().is_some());
    // Test teardown abandons this failed owner explicitly; it never reported a successful stop.
    drop(runtime);
    opener.shutdown().await?;
    assert_eq!(registry.reserved_bytes()?, 0);
    Ok(())
}
