//! Real host ingress receipts coupled to the pure GOOSE source owner.
//! The receiver cases exercise the actual bounded driver projection and host admission.
//! Native capture, engineering publication and browser activation remain separate gates.

use super::{payload, sample, Fixture};
use asn1::Limits as Asn1Limits;
use chrono::Utc;
use commissioning::{
    Command as CommissioningCommand, Context as CommissioningContext,
    Limits as CommissioningLimits, ObservationScope,
};
use group::{Context as GroupContext, Input as GroupInput, Limits as GroupLimits, Sources};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ng_driver_iec61850::dispatch::IecConnector;
use ng_driver_iec61850::{
    config::PathStep,
    goose::{catalog::Wire, group, receiver},
};
use ng_gateway_domain::settings::Southward;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ng_gateway_models::commissioning::Acquisition;
use ng_gateway_models::{
    sample::{time::ProtocolTimeKind, Freshness, PointSample, SampleOrigin},
    value::{data_type::DataType, NGValue},
};
use ng_gateway_runtime::admission::ByteBudget as AdmissionByteBudget;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ng_gateway_sdk::{
    admission::ByteBudget,
    cancellation::Authority,
    installation::InstallationRoot,
    revocation,
    southward::{
        commissioning, model::SouthwardInitContext, preparation::Prepared,
        supervised::SouthwardHandle, transport::noop, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::{
        observer,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
};
use ng_gateway_sdk::{
    error::DriverError,
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    northward::NorthwardData,
    southward::transport::ethernet::EthernetCaptureRegistry,
    supervision::state::Phase,
};
use ng_proto_iec61850::{
    asn1::{
        self,
        retention::{Budget, Limits, Pool},
        DecodeBudget,
    },
    ber::{BitString, Class, EncodeLimits, LengthForm, Tag, Writer},
    goose::{
        binding::{Binding, Declaration, Limits as BindingLimits},
        source::{
            Admission, Commit, Guard, Identity, Ignored, Invalidation, Outcome, Plan, Policy,
            Status,
        },
        supervision::{Policy as TimingPolicy, Reception as SupervisionReception},
        wire::{self, EthernetHeader, Frame, Header, Vlan},
    },
    mms::{
        data::{Data, FloatingPoint},
        model::Shape,
    },
};
use receiver::{
    Context, Field, Input, Limits as ReceiverLimits, Outcome as ReceiverOutcome, PointBinding,
    Reception, Source,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{collections::HashMap, env};
use std::{
    error::Error,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use tokio::{
    process::{Child, Command},
    time,
};
use wire::{Envelope, Limits as WireLimits};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const MEMBERS: [Shape; 4] = [Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean];

/// Host fixture lifetime stays with the caller while the real native factory owns its capabilities.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) struct NativeFactoryFixture {
    _fixture: Fixture,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl NativeFactoryFixture {
    /// Drive the actual host generation observer together with the complete native connector.
    pub(crate) async fn exercise_native(
        &self,
        connector: IecConnector,
        mut publisher: Command,
    ) -> TestResult {
        let (supervisor, mut state) = SupervisorLoop::new(
            connector,
            SupervisorParams::default(),
            Arc::clone(&self._fixture.observer),
            Some(Arc::clone(&self._fixture.ingress) as Arc<dyn SampleIngress>),
        );
        let supervisor = Arc::new(supervisor);
        let owner = Arc::clone(&supervisor).start();
        let capture_ready = time::timeout(Duration::from_secs(3), async {
            loop {
                let phase = state.borrow().phase;
                if phase == Phase::Initializing {
                    return Ok::<_, &'static str>(());
                }
                if phase == Phase::Failed {
                    return Err("native capture failed before source initialization");
                }
                state
                    .changed()
                    .await
                    .map_err(|_| "native supervision stream closed before capture")?;
            }
        })
        .await;
        match capture_ready {
            Ok(Ok(())) => {}
            result => {
                owner.stop().await?;
                return Err(format!("native capture readiness failed: {result:?}").into());
            }
        }
        publisher.kill_on_drop(true);
        let mut peer = match publisher.spawn() {
            Ok(peer) => peer,
            Err(cause) => {
                owner.stop().await?;
                return Err(cause.into());
            }
        };
        let observations = async {
            time::timeout(Duration::from_secs(3), async {
                loop {
                    let phase = state.borrow().phase;
                    if phase == Phase::Connected {
                        break;
                    }
                    if phase == Phase::Failed {
                        return Err("native prepared source failed to initialize");
                    }
                    state
                        .changed()
                        .await
                        .map_err(|_| "native supervision stream closed")?;
                }
                Ok::<_, &'static str>(())
            })
            .await??;
            let snapshot = self
                ._fixture
                .manager
                .get_device_snapshot(10)
                .ok_or("native factory snapshot")?;
            let sample = snapshot.telemetry_entries()[&7].sample.clone();
            assert_eq!(sample.value, Some(NGValue::Boolean(true)));
            assert_eq!(sample.freshness, Freshness::Current);
            assert!(sample.source_time.is_none());
            assert_eq!(sample.origin.source_id.as_deref(), Some("qualified-events"));

            self.observe_installed_window(&supervisor, &mut peer, &sample)
                .await?;
            Ok::<_, Box<dyn Error>>(())
        }
        .await;
        // Stop and join even when an independent observation or publisher fails.
        let stopped = owner.stop().await;
        if peer.try_wait()?.is_none() {
            peer.kill().await?;
            peer.wait().await?;
        }
        stopped?;
        observations
    }

    /// Attach only after a real first sample. Keep the same generation and check
    /// the frozen page boundary after the native publisher exits and TAL expires.
    async fn observe_installed_window(
        &self,
        supervisor: &SupervisorLoop<IecConnector>,
        peer: &mut Child,
        sample: &PointSample,
    ) -> TestResult {
        // Only the existing connected handle can open a monitor. The independent
        // publisher is already sending when the operator attaches this window.
        let generation = self._fixture.ingress.generation()?;
        let handle = supervisor
            .load_handle_at_generation(generation)
            .ok_or("no connected GOOSE handle")?;
        let scope = ObservationScope {
            channel_id: 1,
            revision: 1,
            device: Some("PlantDomain".into()),
            duration_ms: 5_000,
            limits: CommissioningLimits {
                page: 7,
                items: 128,
                work: 128,
                bytes: 1024 * 1024,
            },
        };
        let mut foreign = scope.clone();
        foreign.device = Some("UnselectedDomain".into());
        assert!(matches!(
            handle.prepare_observation(foreign),
            Err(DriverError::ConfigurationError(_))
        ));
        let session = handle.prepare_observation(scope)?;
        let budget = ByteBudget::try_new(2 * 1024 * 1024)?;
        let context = CommissioningContext {
            generation: generation.session_epoch.get(),
            deadline: Instant::now() + Duration::from_secs(5),
            revocations: None,
            cancel: Authority::new(budget.clone())?,
            installation: InstallationRoot::new(&env::current_dir()?, &budget)?,
            budget: budget.clone(),
            response_bytes: 64 * 1024,
        };
        let before = budget.used_bytes();
        let opening = session
            .execute(CommissioningCommand::Open, context.clone())
            .await?;
        assert!(opening.entries.is_empty());
        assert!(matches!(
            session
                .execute(CommissioningCommand::Services, context.clone())
                .await,
            Err(DriverError::InvalidStateError(_))
        ));
        let status = peer.wait().await?;
        if !status.success() {
            return Err("independent prepared-source publisher failed".into());
        }
        time::timeout(Duration::from_secs(2), async {
            loop {
                if self
                    ._fixture
                    .manager
                    .get_device_snapshot(10)
                    .is_some_and(|snapshot| {
                        snapshot.telemetry_entries()[&7].sample.freshness == Freshness::Stale
                    })
                {
                    break;
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        // A TAL expiry is a host freshness change and never supplies a new
        // observation, resets the physical association or creates a new sample.
        let prior = self
            ._fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing expired snapshot")?;
        let stale = &prior.telemetry_entries()[&7].sample;
        assert_eq!(stale.freshness, Freshness::Stale);
        assert_eq!(stale.origin, sample.origin);
        let last_received = u64::try_from(
            stale
                .received_time
                .ok_or("missing last reception")?
                .timestamp_millis(),
        )?;
        let mut page = session
            .execute(CommissioningCommand::Stop, context.clone())
            .await?;
        let mut count = 0u32;
        let mut last = 0;
        loop {
            assert!(page.entries.len() <= 7);
            assert_eq!(page.coverage.gaps, 0);
            assert_eq!(page.coverage.complete, !page.more);
            assert_eq!(page.coverage.first.as_deref(), Some("1"));
            for row in page.entries {
                assert_eq!(row.native_id, r#"["goose","qualified-events",0,[]]"#);
                assert_eq!(row.parent, "PlantDomain");
                assert_eq!(row.key.as_deref(), Some("point-7"));
                assert_eq!(row.configuration["installedDeviceId"], 10);
                assert_eq!(row.configuration["installedPointId"], 7);
                assert!(row.readable && !row.writable && row.unavailable.is_none());
                let value = row.sample.ok_or("missing accepted GOOSE frame")?;
                assert_eq!(value.acquisition, Acquisition::Goose);
                assert!(value.value_present);
                assert_eq!(value.value.as_bool(), Some(true));
                assert_eq!(value.origin.as_ref(), Some(&sample.origin));
                assert_eq!(value.quality.as_ref(), Some(&sample.source_quality));
                assert!(value.source_time.is_none());
                assert!(last <= value.received_ms && value.received_ms <= last_received);
                last = value.received_ms;
                count += 1;
            }
            if !page.more {
                assert_eq!(page.coverage.last, Some(count.to_string()));
                break;
            }
            assert!(count < 80);
            page = session
                .execute(CommissioningCommand::Next, context.clone())
                .await?;
        }
        assert!((1..80).contains(&count));
        assert_eq!(last, last_received);
        session
            .execute(CommissioningCommand::Close, context.clone())
            .await?;
        assert_eq!(budget.used_bytes(), before);
        assert!(supervisor
            .load_handle_at_generation(generation)
            .is_some_and(|owner| Arc::ptr_eq(&owner, &handle)));
        println!(
            "OBSERVED_GOOSE_COMMISSIONING\tframes_seen={count}\tlast_received={last}\t\
             unknown_quality_preserved\tno_stale_as_observation\tno_reconnect"
        );
        Ok(())
    }
}

/// Create a real host admission context without starting a physical acquisition.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn native_factory_context(
    channel: Arc<dyn RuntimeChannel>,
    device: Arc<dyn RuntimeDevice>,
    point: Arc<dyn RuntimePoint>,
    prepared: Prepared,
) -> TestResult<(SouthwardInitContext, NativeFactoryFixture)> {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let context = {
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
            channel_id: channel.id(),
            runtime_channel: channel,
            devices: vec![Arc::clone(&device)],
            points_by_device: HashMap::from([(device.id(), vec![point])]),
            ingress: Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
            prepared: Some(prepared),
            pending_ingress: fixture.manager.runtime.pending_ingress.sdk().clone(),
            ethernet_captures: Arc::clone(&fixture.manager.runtime.ethernet_captures),
            revocations: Arc::new(revocation::Unavailable),
            transport_meter: Arc::new(noop::NoopSouthwardTransportMeter),
            observer_factory: Arc::new(observer::NoopObserverFactory),
        }
    };
    Ok((context, NativeFactoryFixture { _fixture: fixture }))
}

/// Join the actual host source compiler to real Core admission; this is not peer/profile certification.
pub(crate) fn compiled_wire_into_real_receiver(wire: Wire) -> TestResult<Source> {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let mut frame = packet(0)?;
    let view = wire.view();
    frame.ethernet = view.ethernet;
    frame.header = view.header;
    frame.pdu.control_block_reference = view.control_block_reference.to_owned().into();
    frame.pdu.data_set_reference = view.data_set_reference.to_owned().into();
    frame.pdu.goose_id = view.goose_id.map(|value| value.to_owned().into());
    frame.pdu.configuration_revision = view.configuration_revision;
    frame.pdu.flag = Some(view.pdu_flag);
    let member = |index| -> TestResult<Data<'static>> {
        packet(0)?
            .pdu
            .members
            .into_iter()
            .nth(index)
            .ok_or_else(|| "missing fixture member".into())
    };
    frame.pdu.members = vec![
        member(1)?,
        member(0)?,
        member(0)?,
        Data::Float(FloatingPoint::Binary32(1_f32.to_bits())),
        Data::Structure(vec![member(0)?, member(1)?, member(2)?]),
    ];
    let template = group_model(&fixture, 7, "FixtureLD/LLN0$GO$events")?;
    let mut points = template.points;
    points[0].value.member_index = 1;
    points[0].quality = Some(Field {
        member_index: 0,
        path: Vec::new(),
    });
    points[0].time = Some(Field {
        member_index: 4,
        path: vec![PathStep::Component("t".into())],
    });
    let model = wire.into_receiver(template.policy, points, template.limits);
    let mut source = Source::new(
        model,
        Context {
            channel_id: 1,
            source_index: 0,
            source_id: Arc::from("host-compiled-wire"),
            generation: fixture.ingress.generation()?,
            clock_origin: Instant::now(),
            ingress: Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
            retained_frames: Pool::new(128 * 1024)?,
            pending_samples: fixture.manager.runtime.pending_ingress.sdk().clone(),
            ethernet: Arc::clone(&fixture.manager.runtime.ethernet_captures),
        },
    )?;
    let now = Instant::now();
    assert!(matches!(
        source.receive(
            frame,
            Reception {
                received_at: now,
                processed_at: now,
                received_utc: Utc::now(),
                processed_utc: Utc::now()
            }
        )?,
        ReceiverOutcome::Delivered(Commit {
            status: Status::Active,
            ..
        })
    ));
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("compiled receiver snapshot")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Current
    );
    assert!(snapshot.telemetry_entries()[&7]
        .sample
        .source_quality
        .raw
        .is_some());
    assert!(snapshot.telemetry_entries()[&7]
        .sample
        .source_time
        .is_some());
    source.retire(Utc::now())?;
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("retired compiled receiver snapshot")?
            .telemetry_entries()[&7]
            .sample
            .freshness,
        Freshness::Recovering
    );
    Ok(source)
}

/// Moving a local catalog into a receiver retains its actual graph and host admission.
#[test]
fn real_receiver_owns_local_catalog_until_its_retired_source_is_destroyed() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let registry = Arc::clone(&fixture.manager.runtime.ethernet_captures);
    let before = registry.reserved_bytes()?;
    let model = group_model(&fixture, 7, "FixtureLD/LLN0$GO$events")?;
    let graph = Arc::downgrade(&model.declaration.members);
    let identity = Arc::downgrade(&model.declaration.control_block_reference);
    let allowance = model.limits.max_model_bytes;
    let mut source = Source::new(
        model,
        Context {
            channel_id: 1,
            source_index: 0,
            source_id: Arc::from("owned-local-catalog"),
            generation: fixture.ingress.generation()?,
            clock_origin: Instant::now(),
            ingress: Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
            retained_frames: Pool::new(128 * 1024)?,
            pending_samples: fixture.manager.runtime.pending_ingress.sdk().clone(),
            ethernet: Arc::clone(&registry),
        },
    )?;
    assert!(graph.upgrade().is_some());
    assert!(identity.upgrade().is_some());
    assert_eq!(registry.reserved_bytes()?, before + allowance);
    let now = Instant::now();
    assert!(matches!(
        source.receive(
            packet(0)?,
            Reception {
                received_at: now,
                processed_at: now,
                received_utc: Utc::now(),
                processed_utc: Utc::now(),
            }
        )?,
        ReceiverOutcome::Delivered(Commit {
            status: Status::Active,
            ..
        })
    ));
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("snapshot")?
            .telemetry_entries()[&7]
            .sample
            .freshness,
        Freshness::Current
    );
    source.retire(Utc::now())?;
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("snapshot")?
            .telemetry_entries()[&7]
            .sample
            .freshness,
        Freshness::Recovering
    );
    assert_eq!(registry.reserved_bytes()?, before + allowance);
    drop(source);
    assert!(graph.upgrade().is_none());
    assert!(identity.upgrade().is_none());
    assert_eq!(registry.reserved_bytes()?, before);
    Ok(())
}

/// Finite host catalog capacity is shared by concurrent source owners.
#[test]
fn real_receivers_share_the_host_model_budget_and_reject_before_overcommit() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let model = group_model(&fixture, 7, "FixtureLD/LLN0$GO$events")?;
    let allowance = model.limits.max_model_bytes;
    let registry = EthernetCaptureRegistry::new(1, allowance)?;
    let context = |index| -> TestResult<Context> {
        Ok(Context {
            channel_id: 1,
            source_index: index,
            source_id: Arc::from(format!("shared-catalog-{index}")),
            generation: fixture.ingress.generation()?,
            clock_origin: Instant::now(),
            ingress: Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
            retained_frames: Pool::new(128 * 1024)?,
            pending_samples: fixture.manager.runtime.pending_ingress.sdk().clone(),
            ethernet: Arc::clone(&registry),
        })
    };
    let first = Source::new(model, context(0)?)?;
    assert_eq!(registry.reserved_bytes()?, allowance);
    let second = Source::new(
        group_model(&fixture, 8, "FixtureLD/LLN0$GO$others")?,
        context(1)?,
    );
    assert!(matches!(second, Err(DriverError::ResourceExhausted { .. })));
    assert_eq!(registry.reserved_bytes()?, allowance);
    drop(first);
    assert_eq!(registry.reserved_bytes()?, 0);
    let replacement = Source::new(
        group_model(&fixture, 8, "FixtureLD/LLN0$GO$others")?,
        context(2)?,
    )?;
    assert_eq!(registry.reserved_bytes()?, allowance);
    drop(replacement);
    assert_eq!(registry.reserved_bytes()?, 0);
    Ok(())
}

/// Complete unselected siblings still belong to the admitted source catalog.
#[test]
fn real_receiver_rejects_unselected_type_graph_outside_its_model_budget() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let template = group_model(&fixture, 7, "FixtureLD/LLN0$GO$events")?;
    let shapes = [
        Shape::Boolean,
        Shape::Bits(13),
        Shape::Utc,
        Shape::Structure(
            (0..1024)
                .map(|index| (Some(Arc::from(format!("field_{index}"))), Shape::Boolean))
                .collect(),
        ),
    ];
    let model = Input {
        declaration: Declaration {
            members: shapes.into(),
            ..template.declaration
        },
        ..template
    };
    let result = Source::new(
        model,
        Context {
            channel_id: 1,
            source_index: 0,
            source_id: Arc::from("complete-catalog-budget"),
            generation: fixture.ingress.generation()?,
            clock_origin: Instant::now(),
            ingress: Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
            retained_frames: Pool::new(128 * 1024)?,
            pending_samples: fixture.manager.runtime.pending_ingress.sdk().clone(),
            ethernet: Arc::clone(&fixture.manager.runtime.ethernet_captures),
        },
    );
    assert!(matches!(result, Err(DriverError::ResourceExhausted { .. })));
    assert_eq!(
        fixture.manager.runtime.ethernet_captures.reserved_bytes()?,
        0
    );
    Ok(())
}

/// An invalid unprojected scalar cannot hide behind a valid selected value.
#[test]
fn real_receiver_rejects_invalid_unselected_member_type_before_activation() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let template = group_model(&fixture, 7, "FixtureLD/LLN0$GO$events")?;
    let shapes = [
        Shape::Boolean,
        Shape::Bits(13),
        Shape::Utc,
        Shape::Unsigned(0),
    ];
    let model = Input {
        declaration: Declaration {
            members: shapes.into(),
            ..template.declaration
        },
        ..template
    };
    let result = Source::new(
        model,
        Context {
            channel_id: 1,
            source_index: 0,
            source_id: Arc::from("complete-catalog-type"),
            generation: fixture.ingress.generation()?,
            clock_origin: Instant::now(),
            ingress: Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
            retained_frames: Pool::new(128 * 1024)?,
            pending_samples: fixture.manager.runtime.pending_ingress.sdk().clone(),
            ethernet: Arc::clone(&fixture.manager.runtime.ethernet_captures),
        },
    );
    assert!(matches!(result, Err(DriverError::ConfigurationError(_))));
    assert_eq!(
        fixture.manager.runtime.ethernet_captures.reserved_bytes()?,
        0
    );
    Ok(())
}

/// A test-only complete frame builder exercises temporal routing, not peer conformance.
fn group_frame(reference: &str, tal: u32, sequence: u32) -> TestResult<Vec<u8>> {
    let mut writer = Writer::new(EncodeLimits::default())?;
    let context = |number, constructed| Tag::new(Class::Context, constructed, number);
    writer.constructed(
        Tag::new(Class::Application, true, 1),
        LengthForm::Definite,
        |writer| {
            writer.primitive(context(0, false), reference.as_bytes())?;
            writer.unsigned_u64(context(1, false), u64::from(tal))?;
            writer.primitive(context(2, false), b"FixtureLD/LLN0$values")?;
            writer.primitive(context(3, false), b"fixture-events")?;
            writer.primitive(context(4, false), &[0; 8])?;
            writer.unsigned_u64(context(5, false), 1)?;
            writer.unsigned_u64(context(6, false), u64::from(sequence))?;
            writer.unsigned_u64(context(8, false), 42)?;
            writer.unsigned_u64(context(10, false), 4)?;
            writer.constructed(context(11, true), LengthForm::Definite, |writer| {
                writer.primitive(context(3, false), &[0xff])?;
                writer.primitive(context(4, false), &[3, 0, 0x10])?;
                writer.primitive(context(17, false), &[0, 0, 0, 2, 0x12, 0x34, 0x56, 0x9f])?;
                writer.primitive(context(3, false), &[0xff])
            })
        },
    )?;
    let payload = writer.finish()?;
    let length = u16::try_from(payload.len() + 8)?;
    let mut frame = vec![
        1, 12, 205, 1, 0, 1, 2, 17, 34, 51, 68, 85, 0x81, 0, 0xa0, 0, 0x88, 0xb8, 0x10, 0,
    ];
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(&[0; 4]);
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// One explicit source model with a distinct point, before any physical capture opens.
fn group_model(fixture: &Fixture, point: i32, reference: &'static str) -> TestResult<Input> {
    let device = Arc::clone(
        &fixture
            .manager
            .runtime
            .index
            .devices
            .get(&10)
            .ok_or("device")?
            .config,
    );
    Ok(Input {
        declaration: Declaration {
            ethernet: EthernetHeader {
                source: [2, 17, 34, 51, 68, 85],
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
            members: MEMBERS.into(),
        },
        policy: Policy {
            timing: TimingPolicy {
                tal_multiplier: 1,
                offset_ms: 0,
                max_tal_ms: 5000,
            },
            retention: limits(),
            recovery_confirmations: 2,
        },
        points: vec![PointBinding {
            device,
            point: fixture.manager.get_runtime_point(point).ok_or("point")?,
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
    })
}

/// Two independent sources share the real host budget and original connection fence.
fn source_group(fixture: &Fixture, registry: &Arc<EthernetCaptureRegistry>) -> TestResult<Sources> {
    Ok(Sources::new(
        vec![
            GroupInput {
                id: Arc::from("first"),
                model: group_model(fixture, 7, "FixtureLD/LLN0$GO$events")?.into(),
            },
            GroupInput {
                id: Arc::from("second"),
                model: group_model(fixture, 8, "FixtureLD/LLN0$GO$others")?.into(),
            },
        ],
        GroupContext {
            channel_id: 1,
            generation: fixture.ingress.generation()?,
            clock_origin: Instant::now(),
            ingress: Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
            pending_samples: fixture.manager.runtime.pending_ingress.sdk().clone(),
            ethernet: Arc::clone(registry),
        },
        GroupLimits {
            max_sources: 2,
            max_points: 2,
            max_model_bytes: 128 * 1024,
            max_retained_frame_bytes: 128 * 1024,
            max_retained_sample_bytes: 128 * 1024,
            decode: Asn1Limits::default(),
            wire: WireLimits::default(),
            freshness_retry_ms: 10,
        },
    )?)
}

/// Busy healthy input expires another source and cannot accumulate obsolete timer entries.
#[test]
fn real_source_group_expires_an_independent_source_during_continuous_healthy_input() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let mut sources = source_group(&fixture, &registry)?;
    for (reference, tal) in [
        ("FixtureLD/LLN0$GO$events", 50),
        ("FixtureLD/LLN0$GO$others", 5000),
    ] {
        let frame = group_frame(reference, tal, 0)?;
        sources.receive(
            &frame,
            frame.len(),
            Reception {
                received_at: Instant::now(),
                processed_at: Instant::now(),
                received_utc: Utc::now(),
                processed_utc: Utc::now(),
            },
        )?;
    }
    let until = sources.next_deadline().ok_or("deadline")? + Duration::from_millis(5);
    let mut sequence = 1;
    while Instant::now() <= until {
        let frame = group_frame("FixtureLD/LLN0$GO$others", 5000, sequence)?;
        sources.receive(
            &frame,
            frame.len(),
            Reception {
                received_at: Instant::now(),
                processed_at: Instant::now(),
                received_utc: Utc::now(),
                processed_utc: Utc::now(),
            },
        )?;
        assert!(sources.scheduled_count() <= 2);
        sequence += 1;
    }
    // The OS can deschedule this thread between its last receive and the
    // loop condition. Deliver an actual healthy frame after the observed
    // boundary so that the test still exercises receive-driven expiry.
    let frame = group_frame("FixtureLD/LLN0$GO$others", 5000, sequence)?;
    let now = Instant::now();
    let wall = Utc::now();
    sources.receive(
        &frame,
        frame.len(),
        Reception {
            received_at: now,
            processed_at: now,
            received_utc: wall,
            processed_utc: wall,
        },
    )?;
    assert!(sources.scheduled_count() <= 2);
    let states = sources.inspect().collect::<Vec<_>>();
    assert_eq!(states[0].status, Status::Expired);
    assert_eq!(states[1].status, Status::Active);
    assert_eq!(states[1].source_epoch, 1);
    assert!(states[1].counters.delivered > 1);
    let snapshot = fixture.manager.get_device_snapshot(10).ok_or("snapshot")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.freshness,
        Freshness::Stale
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.freshness,
        Freshness::Current
    );
    assert!(registry.reserved_bytes()? > 0);
    drop(sources);
    assert_eq!(registry.reserved_bytes()?, 0);
    assert_eq!(
        fixture.manager.runtime.pending_ingress.host().used_bytes(),
        fixture.retained_baseline_bytes()
    );
    Ok(())
}

/// A real Core rejection remains source-local; another source keeps its original epoch.
#[test]
fn real_source_group_preserves_healthy_peers_after_one_host_projection_is_rejected() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let mut sources = source_group(&fixture, &registry)?;
    let second = group_frame("FixtureLD/LLN0$GO$others", 5000, 0)?;
    sources.receive(
        &second,
        second.len(),
        Reception {
            received_at: Instant::now(),
            processed_at: Instant::now(),
            received_utc: Utc::now(),
            processed_utc: Utc::now(),
        },
    )?;
    fixture.manager.runtime.index.point_entries_by_id.remove(&7);
    let first = group_frame("FixtureLD/LLN0$GO$events", 5000, 0)?;
    sources.receive(
        &first,
        first.len(),
        Reception {
            received_at: Instant::now(),
            processed_at: Instant::now(),
            received_utc: Utc::now(),
            processed_utc: Utc::now(),
        },
    )?;
    let second = group_frame("FixtureLD/LLN0$GO$others", 5000, 1)?;
    sources.receive(
        &second,
        second.len(),
        Reception {
            received_at: Instant::now(),
            processed_at: Instant::now(),
            received_utc: Utc::now(),
            processed_utc: Utc::now(),
        },
    )?;
    let states = sources.inspect().collect::<Vec<_>>();
    assert_eq!(states[0].status, Status::Recovering);
    assert_eq!(states[0].counters.failures, 1);
    assert!(!states[0].failure.is_empty());
    assert_eq!(states[1].status, Status::Active);
    assert_eq!(states[1].source_epoch, 1);
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("snapshot")?
            .telemetry_entries()[&8]
            .sample
            .freshness,
        Freshness::Current
    );
    fixture.phase(Phase::Reconnecting);
    fixture.phase(Phase::Connecting);
    assert!(sources.check_generation().is_err());
    Ok(())
}

/// Native filtering takes precedence over a deliberately malformed ASN.1 payload.
#[test]
fn real_source_group_filters_foreign_native_identity_before_any_pdu_decode() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let registry = EthernetCaptureRegistry::new(1, 8 * 1024 * 1024)?;
    let mut sources = source_group(&fixture, &registry)?;
    let mut frame = group_frame("FixtureLD/LLN0$GO$events", 5000, 0)?;
    frame[6] = 4;
    frame[26] = 0xff;
    sources.receive(
        &frame,
        frame.len(),
        Reception {
            received_at: Instant::now(),
            processed_at: Instant::now(),
            received_utc: Utc::now(),
            processed_utc: Utc::now(),
        },
    )?;
    assert_eq!(sources.rejected_frames(), (1, 0));
    assert_eq!(sources.scheduled_count(), 0);
    assert!(sources
        .inspect()
        .all(|source| source.status == Status::Unknown));
    Ok(())
}

fn limits() -> Limits {
    Limits {
        max_depth: 16,
        max_nodes: 4096,
        max_bytes: 64 * 1024,
    }
}

fn source(generation: IngressGeneration, pool: &Arc<Pool>) -> TestResult<Guard> {
    Ok(Guard::new(
        Identity {
            scope: 1,
            model_generation: generation.config_epoch.get(),
            capture_generation: generation.session_epoch.get(),
            source_index: 0,
        },
        Binding::new(
            Declaration {
                ethernet: EthernetHeader {
                    source: [2, 17, 34, 51, 68, 85],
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
                members: MEMBERS.into(),
            },
            binding_limits(),
        )?,
        Policy {
            timing: TimingPolicy {
                tal_multiplier: 1,
                offset_ms: 0,
                max_tal_ms: 5000,
            },
            retention: limits(),
            recovery_confirmations: 2,
        },
        Arc::clone(pool),
    )?)
}

/// Compile the driver adapter from the exact same immutable source and registered Core points.
fn receiver(
    fixture: &Fixture,
    pool: &Arc<Pool>,
    ingress: Arc<dyn SampleIngress>,
) -> TestResult<Source> {
    let generation = fixture.ingress.generation()?;
    let device = Arc::clone(
        &fixture
            .manager
            .runtime
            .index
            .devices
            .get(&10)
            .ok_or("device")?
            .config,
    );
    let points = [(7, 0), (8, 3)]
        .into_iter()
        .map(|(point, member_index)| {
            Ok(PointBinding {
                device: Arc::clone(&device),
                point: fixture.manager.get_runtime_point(point).ok_or("point")?,
                value: Field {
                    member_index,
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
            })
        })
        .collect::<TestResult<Vec<_>>>()?;
    let model = Input {
        declaration: Declaration {
            ethernet: EthernetHeader {
                source: [2, 17, 34, 51, 68, 85],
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
            members: MEMBERS.into(),
        },
        policy: Policy {
            timing: TimingPolicy {
                tal_multiplier: 1,
                offset_ms: 0,
                max_tal_ms: 5000,
            },
            retention: limits(),
            recovery_confirmations: 2,
        },
        points,
        limits: ReceiverLimits {
            max_points: 2,
            max_devices: 1,
            max_model_bytes: 16 * 1024,
            max_type_depth: 64,
            max_type_nodes: 65_536,
            max_output_bytes: 16 * 1024,
        },
    };
    Ok(Source::new(
        model,
        Context {
            channel_id: 1,
            source_index: 0,
            source_id: Arc::from("goose-driver-fixture"),
            generation,
            clock_origin: Instant::now(),
            ingress,
            retained_frames: Arc::clone(pool),
            pending_samples: fixture.manager.runtime.pending_ingress.sdk().clone(),
            ethernet: Arc::clone(&fixture.manager.runtime.ethernet_captures),
        },
    )?)
}

/// Header event time and member clock/quality stay distinct through actual Core storage.
#[test]
fn real_receiver_preserves_full_quality_member_time_and_owned_bytes_through_tal() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let pool = Pool::new(128 * 1024)?;
    let samples = fixture.manager.runtime.pending_ingress.host().clone();
    let mut receiver = receiver(
        &fixture,
        &pool,
        Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
    )?;
    let mut frame = packet(0)?;
    frame.pdu.timestamp = [0; 8];
    let Data::UtcTime(member_time) = &frame.pdu.members[2] else {
        return Err("member UTC missing".into());
    };
    let member_seconds = u32::from_be_bytes(member_time[..4].try_into()?);
    assert!(matches!(
        receiver.receive(
            frame,
            Reception {
                received_at: Instant::now(),
                processed_at: Instant::now(),
                received_utc: Utc::now(),
                processed_utc: Utc::now()
            }
        )?,
        ReceiverOutcome::Delivered(Commit {
            status: Status::Active,
            ..
        })
    ));
    let current = fixture.manager.get_device_snapshot(10).ok_or("snapshot")?;
    for point in [7, 8] {
        let sample = current.telemetry_entries()[&point].sample.clone();
        assert_eq!(sample.freshness, Freshness::Current);
        assert_eq!(
            sample
                .source_time
                .ok_or("member source time lost")?
                .timestamp(),
            i64::from(member_seconds)
        );
        assert!(sample.time_quality.is_some());
        assert!(sample.source_quality.raw.is_some());
        assert_eq!(
            sample.protocol_time.map(|time| time.kind),
            Some(ProtocolTimeKind::DatasetStateChanged)
        );
        assert_eq!(
            sample
                .protocol_time
                .ok_or("header time lost")?
                .time
                .timestamp(),
            0
        );
        assert_eq!(
            sample.origin.source_id.as_deref(),
            Some("goose-driver-fixture")
        );
    }
    assert!(pool.used_bytes() > 0);
    assert!(samples.used_bytes() > AdmissionByteBudget::control_bytes().expect("root layout"));
    receiver.advance(
        receiver.next_deadline()?.ok_or("source deadline")?,
        Utc::now(),
    )?;
    let stale = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("stale snapshot")?;
    for point in [7, 8] {
        let old = current.telemetry_entries()[&point].sample.clone();
        let new = stale.telemetry_entries()[&point].sample.clone();
        assert_eq!(new.freshness, Freshness::Stale);
        assert_eq!(new.value, old.value);
        assert_eq!(new.source_quality, old.source_quality);
        assert_eq!(new.source_time, old.source_time);
        assert_eq!(new.time_quality, old.time_quality);
        assert_eq!(new.received_time, old.received_time);
    }
    drop(receiver);
    assert_eq!(pool.used_bytes(), 0);
    assert_eq!(samples.used_bytes(), fixture.retained_baseline_bytes());
    Ok(())
}

/// Capture loss withdraws Current atomically and retains a refused freshness obligation.
#[test]
fn real_receiver_capture_retirement_preserves_evidence_and_retries_refused_withdrawal() -> TestResult
{
    for refuse_first in [false, true] {
        let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
        let pool = Pool::new(128 * 1024)?;
        let budget = fixture.manager.runtime.pending_ingress.host().clone();
        let mut source = receiver(
            &fixture,
            &pool,
            Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
        )?;
        source.receive(
            packet(0)?,
            Reception {
                received_at: Instant::now(),
                processed_at: Instant::now(),
                received_utc: Utc::now(),
                processed_utc: Utc::now(),
            },
        )?;
        let original = fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("original capture baseline")?;
        let removed = if refuse_first {
            Some(
                fixture
                    .manager
                    .runtime
                    .index
                    .point_entries_by_id
                    .remove(&8)
                    .ok_or("point admission fence")?,
            )
        } else {
            None
        };
        let withdrawal = source.retire(Utc::now());
        assert_eq!(withdrawal.is_err(), refuse_first);
        assert_eq!(source.status(), Status::Recovering);
        assert_eq!(source.freshness_pending(), refuse_first);
        assert_eq!(source.next_deadline()?, None);
        if let Some((id, entry)) = removed {
            fixture
                .manager
                .runtime
                .index
                .point_entries_by_id
                .insert(id, entry);
            source.advance(Instant::now(), Utc::now())?;
        }
        assert!(!source.freshness_pending());
        assert!(matches!(
            source.receive(
                packet(1)?,
                Reception {
                    received_at: Instant::now(),
                    processed_at: Instant::now(),
                    received_utc: Utc::now(),
                    processed_utc: Utc::now(),
                }
            )?,
            ReceiverOutcome::Ignored(Ignored::RetiredCapture)
        ));
        let withdrawn = fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("withdrawn capture baseline")?;
        for point in [7, 8] {
            let before = original.telemetry_entries()[&point].sample.clone();
            let after = withdrawn.telemetry_entries()[&point].sample.clone();
            assert_eq!(after.freshness, Freshness::Recovering);
            assert_eq!(after.value, before.value);
            assert_eq!(after.source_quality, before.source_quality);
            assert_eq!(after.source_time, before.source_time);
            assert_eq!(after.time_quality, before.time_quality);
            assert_eq!(after.received_time, before.received_time);
            assert_eq!(after.origin, before.origin);
        }
        drop(source);
        assert_eq!(pool.used_bytes(), 0);
        assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    }
    Ok(())
}

/// Generation withdrawal is authoritative even when source-local batch admission is refused.
#[test]
fn real_generation_retirement_withdraws_all_points_without_replaying_a_rejected_batch() -> TestResult
{
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    let registry = EthernetCaptureRegistry::new(1, 4 * 1024 * 1024)?;
    let mut sources = source_group(&fixture, &registry)?;
    for reference in ["FixtureLD/LLN0$GO$events", "FixtureLD/LLN0$GO$others"] {
        let frame = group_frame(reference, 5000, 0)?;
        sources.receive(
            &frame,
            frame.len(),
            Reception {
                received_at: Instant::now(),
                processed_at: Instant::now(),
                received_utc: Utc::now(),
                processed_utc: Utc::now(),
            },
        )?;
    }
    let original = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("original source state")?;
    let removed = fixture
        .manager
        .runtime
        .index
        .point_entries_by_id
        .remove(&8)
        .ok_or("point admission")?;
    assert!(sources.retire(Utc::now()).is_err());
    sources.retire_generation(Utc::now())?;
    assert!(matches!(
        fixture.ingress.generation(),
        Err(IngressError::Inactive)
    ));
    let withdrawn = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("withdrawn state")?;
    for point in [7, 8] {
        let before = original.telemetry_entries()[&point].sample.clone();
        let after = withdrawn.telemetry_entries()[&point].sample.clone();
        assert_eq!(after.freshness, Freshness::Stale);
        assert_eq!(after.value, before.value);
        assert_eq!(after.source_quality, before.source_quality);
        assert_eq!(after.source_time, before.source_time);
        assert_eq!(after.time_quality, before.time_quality);
        assert_eq!(after.received_time, before.received_time);
        assert_eq!(after.origin, before.origin);
    }
    assert!(sources.inspect().all(|source| !source.freshness_pending));
    assert_eq!(sources.scheduled_count(), 0);
    fixture
        .manager
        .runtime
        .index
        .point_entries_by_id
        .insert(removed.0, removed.1);
    assert!(matches!(
        fixture.ingress.accept(
            generation,
            &payload(vec![sample(7, NGValue::Boolean(true))])
        ),
        Err(IngressError::Inactive)
    ));
    sources.retire_generation(Utc::now())?;
    drop(sources);
    assert_eq!(registry.reserved_bytes()?, 0);
    Ok(())
}

/// A late old-session cleanup must neither fence nor stale a newer accepted baseline.
#[test]
fn real_generation_retirement_preserves_a_newer_connection_and_rejects_a_foreign_scope(
) -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let old = fixture.ingress.generation()?;
    fixture
        .ingress
        .accept(old, &payload(vec![sample(7, NGValue::Boolean(true))]))?;
    fixture.phase(Phase::Reconnecting);
    fixture.phase(Phase::Connecting);
    let current = fixture.ingress.generation()?;
    fixture
        .ingress
        .accept(current, &payload(vec![sample(7, NGValue::Boolean(false))]))?;
    let before = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("newer baseline")?;
    fixture.ingress.retire_generation(old)?;
    assert_eq!(fixture.ingress.generation()?, current);
    let after = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("preserved baseline")?;
    assert_eq!(
        after.telemetry_entries()[&7].sample,
        before.telemetry_entries()[&7].sample
    );
    for generation in [
        IngressGeneration {
            config_epoch: current
                .config_epoch
                .checked_next()
                .expect("test epoch can advance"),
            ..current
        },
        IngressGeneration {
            session_epoch: current
                .session_epoch
                .checked_next()
                .expect("test epoch can advance"),
            ..current
        },
    ] {
        assert!(matches!(
            fixture.ingress.retire_generation(generation),
            Err(IngressError::ObsoleteGeneration)
        ));
        assert_eq!(fixture.ingress.generation()?, current);
    }
    Ok(())
}

/// One unregistered member point rejects the entire actual projected source baseline.
#[test]
fn real_receiver_cannot_publish_partial_current_when_one_projected_point_is_absent() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let pool = Pool::new(128 * 1024)?;
    let mut receiver = receiver(
        &fixture,
        &pool,
        Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
    )?;
    fixture.manager.runtime.index.point_entries_by_id.remove(&8);
    assert!(receiver
        .receive(
            packet(0)?,
            Reception {
                received_at: Instant::now(),
                processed_at: Instant::now(),
                received_utc: Utc::now(),
                processed_utc: Utc::now()
            }
        )
        .is_err());
    assert_eq!(receiver.status(), Status::Recovering);
    let snapshot = fixture.manager.get_device_snapshot(10);
    assert!(snapshot.as_ref().is_none_or(|snapshot| snapshot
        .telemetry_entries()
        .values()
        .all(|entry| entry.sample.freshness != Freshness::Current)));
    assert_eq!(
        fixture.manager.runtime.pending_ingress.host().used_bytes(),
        fixture.retained_baseline_bytes()
    );
    assert_eq!(pool.used_bytes(), 0);
    Ok(())
}

/// A source cannot obtain a fresh host fence to reuse an old capture attempt.
#[test]
fn real_receiver_rejects_an_old_capture_generation_without_rebinding_its_source() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let pool = Pool::new(128 * 1024)?;
    let mut receiver = receiver(
        &fixture,
        &pool,
        Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
    )?;
    receiver.receive(
        packet(0)?,
        Reception {
            received_at: Instant::now(),
            processed_at: Instant::now(),
            received_utc: Utc::now(),
            processed_utc: Utc::now(),
        },
    )?;
    fixture.phase(Phase::Reconnecting);
    fixture.phase(Phase::Connecting);
    assert!(receiver
        .receive(
            packet(1)?,
            Reception {
                received_at: Instant::now(),
                processed_at: Instant::now(),
                received_utc: Utc::now(),
                processed_utc: Utc::now()
            }
        )
        .is_err());
    assert_eq!(receiver.status(), Status::Recovering);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("old snapshot")?;
    assert!(snapshot
        .telemetry_entries()
        .values()
        .all(|entry| entry.sample.freshness != Freshness::Current));
    Ok(())
}

/// Overloaded sample admission never acquires a complete wire/source delivery baseline.
#[test]
fn real_receiver_reserves_shared_sample_bytes_before_copying_or_host_admission() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let pool = Pool::new(128 * 1024)?;
    let budget = fixture.manager.runtime.pending_ingress.host().clone();
    let blocked = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("budget lease")?;
    let mut receiver = receiver(
        &fixture,
        &pool,
        Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
    )?;
    assert!(receiver
        .receive(
            packet(0)?,
            Reception {
                received_at: Instant::now(),
                processed_at: Instant::now(),
                received_utc: Utc::now(),
                processed_utc: Utc::now()
            }
        )
        .is_err());
    assert_eq!(receiver.status(), Status::Recovering);
    assert_eq!(pool.used_bytes(), 0);
    drop(blocked);
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    assert!(matches!(
        receiver.receive(
            packet(1)?,
            Reception {
                received_at: Instant::now(),
                processed_at: Instant::now(),
                received_utc: Utc::now(),
                processed_utc: Utc::now()
            }
        )?,
        ReceiverOutcome::Probing { .. }
    ));
    assert!(matches!(
        receiver.receive(
            packet(2)?,
            Reception {
                received_at: Instant::now(),
                processed_at: Instant::now(),
                received_utc: Utc::now(),
                processed_utc: Utc::now()
            }
        )?,
        ReceiverOutcome::Delivered(Commit {
            status: Status::Active,
            ..
        })
    ));
    Ok(())
}

/// A valid heartbeat renews the actual complete host baseline without another sample copy.
#[test]
fn real_receiver_reuses_unchanged_samples_under_an_exact_live_output_reservation() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let pool = Pool::new(128 * 1024)?;
    let budget = fixture.manager.runtime.pending_ingress.host().clone();
    let mut receiver = receiver(
        &fixture,
        &pool,
        Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
    )?;
    receiver.receive(
        packet(0)?,
        Reception {
            received_at: Instant::now(),
            processed_at: Instant::now(),
            received_utc: Utc::now(),
            processed_utc: Utc::now(),
        },
    )?;
    let wire_charge = pool.used_bytes();
    let sample_charge = budget.used_bytes();
    let blocked = budget
        .reserve(budget.limit() - sample_charge)
        .ok_or("remaining budget")?;
    let before = fixture.manager.get_device_snapshot(10).ok_or("baseline")?;
    assert!(matches!(
        receiver.receive(
            packet(1)?,
            Reception {
                received_at: Instant::now(),
                processed_at: Instant::now(),
                received_utc: Utc::now(),
                processed_utc: Utc::now()
            }
        )?,
        ReceiverOutcome::Delivered(Commit {
            status: Status::Active,
            ..
        })
    ));
    assert_eq!(pool.used_bytes(), wire_charge);
    assert_eq!(budget.used_bytes(), budget.limit());
    let after = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("renewed baseline")?;
    for point in [7, 8] {
        let old = before.telemetry_entries()[&point].sample.clone();
        let new = after.telemetry_entries()[&point].sample.clone();
        assert_eq!(new.value, old.value);
        assert_eq!(new.source_quality, old.source_quality);
        assert_eq!(new.source_time, old.source_time);
        assert_eq!(new.origin, old.origin);
    }
    drop(blocked);
    drop(receiver);
    assert_eq!(budget.used_bytes(), fixture.retained_baseline_bytes());
    Ok(())
}

/// Delay only return of the genuine Core receipt; the publication instant remains unchanged.
#[derive(Debug)]
struct SlowIngress {
    inner: Arc<dyn SampleIngress>,
}

impl SampleIngress for SlowIngress {
    fn retire_generation(&self, generation: IngressGeneration) -> Result<(), IngressError> {
        self.inner.retire_generation(generation)
    }

    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        self.inner.generation()
    }

    fn accept(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        self.inner.accept(generation, data)
    }

    fn accept_before(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let receipt = self.inner.accept_before(generation, data, deadline)?;
        thread::sleep(Duration::from_millis(150));
        Ok(receipt)
    }

    fn accept_with_work(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
        work: &mut IngressWork,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let receipt = self
            .inner
            .accept_with_work(generation, data, deadline, work)?;
        if deadline.is_some() {
            thread::sleep(Duration::from_millis(150));
        }
        Ok(receipt)
    }

    fn accept_patches(
        &self,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        self.inner.accept_patches(generation, patches)
    }
}

/// Slow completion must immediately publish Stale after a genuine early Core admission.
#[test]
fn real_receiver_finishes_late_host_receipts_with_stale_values_and_original_member_evidence(
) -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let pool = Pool::new(128 * 1024)?;
    let host: Arc<dyn SampleIngress> = Arc::new(SlowIngress {
        inner: Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
    });
    let mut receiver = receiver(&fixture, &pool, host)?;
    let mut frame = packet(0)?;
    frame.pdu.time_allowed_to_live = 100;
    let outcome = receiver.receive(
        frame,
        Reception {
            received_at: Instant::now(),
            processed_at: Instant::now(),
            received_utc: Utc::now(),
            processed_utc: Utc::now(),
        },
    )?;
    assert!(matches!(
        outcome,
        ReceiverOutcome::Delivered(Commit {
            status: Status::Expired,
            ..
        })
    ));
    assert_eq!(receiver.status(), Status::Expired);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("late snapshot")?;
    for point in [7, 8] {
        let sample = snapshot.telemetry_entries()[&point].sample.clone();
        assert_eq!(sample.freshness, Freshness::Stale);
        assert!(sample.value.is_some());
        assert!(sample.source_quality.raw.is_some());
        assert!(sample.source_time.is_some());
        assert!(sample.state_changed_at > sample.received_time.ok_or("original receipt time")?);
    }
    assert!(!receiver.freshness_pending());
    Ok(())
}

/// Anonymous axes and cross-member companions project atomically across business devices.
#[test]
fn real_receiver_projects_nested_arrays_and_distinct_companion_members_across_devices() -> TestResult
{
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    fixture.register_second_device()?;
    let shapes = [
        Shape::Array {
            count: 2,
            element: Box::new(Shape::Array {
                count: 3,
                element: Box::new(Shape::Structure(vec![
                    (Some(Arc::from("stVal")), Shape::Boolean),
                    (Some(Arc::from("q")), Shape::Bits(13)),
                    (Some(Arc::from("t")), Shape::Utc),
                ])),
            }),
        },
        Shape::Bits(13),
        Shape::Utc,
        Shape::Signed(32),
    ];
    let mut bindings = Vec::new();
    for (point, device, member) in [(7, 10, 0), (9, 11, 3)] {
        let field = |member_index, name: &str| Field {
            member_index,
            path: if point == 7 {
                vec![
                    PathStep::Index(0),
                    PathStep::Index(2),
                    PathStep::Component(name.into()),
                ]
            } else {
                Vec::new()
            },
        };
        bindings.push(PointBinding {
            device: Arc::clone(
                &fixture
                    .manager
                    .runtime
                    .index
                    .devices
                    .get(&device)
                    .ok_or("device")?
                    .config,
            ),
            point: fixture.manager.get_runtime_point(point).ok_or("point")?,
            value: field(member, "stVal"),
            quality: Some(field(if point == 7 { 0 } else { 1 }, "q")),
            time: Some(field(if point == 7 { 0 } else { 2 }, "t")),
        });
    }
    let pool = Pool::new(128 * 1024)?;
    let generation = fixture.ingress.generation()?;
    let mut source = Source::new(
        Input {
            declaration: Declaration {
                ethernet: EthernetHeader {
                    source: [2, 17, 34, 51, 68, 85],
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
                members: shapes.into(),
            },
            policy: Policy {
                timing: TimingPolicy {
                    tal_multiplier: 1,
                    offset_ms: 0,
                    max_tal_ms: 5000,
                },
                retention: limits(),
                recovery_confirmations: 2,
            },
            points: bindings,
            limits: ReceiverLimits {
                max_points: 2,
                max_devices: 2,
                max_model_bytes: 16 * 1024,
                max_type_depth: 64,
                max_type_nodes: 65_536,
                max_output_bytes: 16 * 1024,
            },
        },
        Context {
            channel_id: 1,
            source_index: 0,
            source_id: Arc::from("nested-source"),
            generation,
            clock_origin: Instant::now(),
            ingress: Arc::clone(&fixture.ingress) as Arc<dyn SampleIngress>,
            retained_frames: pool,
            pending_samples: fixture.manager.runtime.pending_ingress.sdk().clone(),
            ethernet: Arc::clone(&fixture.manager.runtime.ethernet_captures),
        },
    )?;
    let quality = BitString::new(3, &[0, 0x10])?;
    let mut frame = packet(0)?;
    frame.pdu.members[0] = Data::Array(
        (0..2)
            .map(|outer| {
                Data::Array(
                    (0..3)
                        .map(|inner| {
                            Data::Structure(vec![
                                Data::Boolean(!(outer == 0 && inner == 2)),
                                Data::BitString(quality.into()),
                                Data::UtcTime([0, 0, 0, 3, 0, 0, 0, 0x60]),
                            ])
                        })
                        .collect(),
                )
            })
            .collect(),
    );
    frame.pdu.members[3] = Data::Integer(-1234);
    assert!(matches!(
        source.receive(
            frame,
            Reception {
                received_at: Instant::now(),
                processed_at: Instant::now(),
                received_utc: Utc::now(),
                processed_utc: Utc::now()
            }
        )?,
        ReceiverOutcome::Delivered(_)
    ));
    let first = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("first snapshot")?;
    let second = fixture
        .manager
        .get_device_snapshot(11)
        .ok_or("second snapshot")?;
    assert_eq!(
        first.telemetry_entries()[&7].sample.value,
        Some(NGValue::Boolean(false))
    );
    assert_eq!(
        second.telemetry_entries()[&9].sample.value,
        Some(NGValue::Int32(-1234))
    );
    assert_eq!(
        first.telemetry_entries()[&7]
            .sample
            .source_time
            .ok_or("nested time")?
            .timestamp(),
        3
    );
    assert_eq!(
        second.telemetry_entries()[&9]
            .sample
            .source_time
            .ok_or("companion time")?
            .timestamp(),
        2
    );
    let clock = first.telemetry_entries()[&7]
        .sample
        .time_quality
        .clone()
        .ok_or("clock quality")?;
    assert!(clock.clock_failure == Some(true) && clock.clock_not_synchronized == Some(true));
    assert_eq!(
        first.telemetry_entries()[&7].sample.origin,
        second.telemetry_entries()[&9].sample.origin
    );
    source.advance(source.next_deadline()?.ok_or("deadline")?, Utc::now())?;
    for (device, point) in [(10, 7), (11, 9)] {
        assert_eq!(
            fixture
                .manager
                .get_device_snapshot(device)
                .ok_or("stale snapshot")?
                .telemetry_entries()[&point]
                .sample
                .freshness,
            Freshness::Stale
        );
    }
    Ok(())
}

fn packet(sequence: u32) -> TestResult<Frame<'static>> {
    let text = include_str!(
        "../../../../../ng-gateway-protocols/iec61850/tests/fixtures/goose_peer_vectors.txt"
    )
    .lines()
    .find_map(|line| line.strip_prefix("vlan_zero="))
    .ok_or("missing reference frame")?;
    let bytes = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16))
        .collect::<Result<Vec<_>, _>>()?;
    let mut decode = DecodeBudget::new(Asn1Limits::default())?;
    let mut frame = Envelope::parse(&bytes, bytes.len(), (WireLimits::default()).max_frame_bytes)
        .and_then(|envelope| envelope.decode(WireLimits::default(), &mut decode))?;
    frame.pdu.sequence_number = sequence;
    Ok(frame.retain(&mut Budget::new(limits())?)?)
}

fn elapsed(base: Instant, at: Instant) -> TestResult<u64> {
    Ok(u64::try_from(
        at.checked_duration_since(base)
            .ok_or("receipt precedes source clock")?
            .as_millis(),
    )?)
}

fn project(plan: &Plan<'_>, generation: IngressGeneration) -> TestResult<[NorthwardData; 1]> {
    let window = plan.window();
    let mut samples = Vec::new();
    for (point, member) in [(7, 0), (8, 3)] {
        let Data::Boolean(value) = plan.frame()?.pdu.members[member] else {
            return Err("fixture boolean member changed type".into());
        };
        let mut sample = sample(point, NGValue::Boolean(value));
        sample.origin = SampleOrigin {
            source_id: Some(Arc::from("goose-fixture")),
            config_epoch: Some(generation.config_epoch),
            session_epoch: Some(generation.session_epoch),
            source_epoch: Some(window.source_epoch),
        };
        samples.push(sample);
    }
    Ok(payload(samples))
}

fn stale(fixture: &Fixture, generation: IngressGeneration) -> TestResult {
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("no delivered snapshot")?;
    let samples = [7, 8]
        .iter()
        .map(|point| {
            snapshot.telemetry_entries()[point]
                .sample
                .with_freshness(Freshness::Stale, Utc::now())
        })
        .collect::<Vec<PointSample>>();
    let receipt = fixture.ingress.accept(generation, &payload(samples))?;
    assert_eq!(receipt.accepted_samples, 2);
    Ok(())
}

#[test]
fn real_core_receipt_seals_all_projected_points_with_the_exact_source_generation() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    let pool = Pool::new(128 * 1024)?;
    let mut source = source(generation, &pool)?;
    let base = Instant::now();
    let Outcome::Plan(plan) = source.plan(
        packet(0)?,
        SupervisionReception {
            received_at_ms: elapsed(base, Instant::now())?,
            processed_at_ms: elapsed(base, Instant::now())?,
        },
    )?
    else {
        return Err("baseline plan missing".into());
    };
    let window = plan.window();
    let receipt = fixture.ingress.accept_before(
        generation,
        &project(&plan, generation)?,
        base + Duration::from_millis(window.deadline_ms),
    )?;
    assert_eq!(receipt.receipt.accepted_samples, 2);
    let commit = plan.commit(
        Admission {
            window,
            admitted_at_ms: elapsed(base, receipt.admitted_no_later_than)?,
        },
        elapsed(base, Instant::now())?,
    )?;
    assert_eq!(commit.status, Status::Active);
    assert_eq!(source.status(), Status::Active);
    assert_eq!(source.source_epoch(), 1);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("no baseline snapshot")?;
    for point in [7, 8] {
        let sample = snapshot.telemetry_entries()[&point].sample.clone();
        assert_eq!(sample.value, Some(NGValue::Boolean(true)));
        assert_eq!(sample.freshness, Freshness::Current);
        assert_eq!(sample.origin.source_epoch, Some(commit.source_epoch));
        assert_eq!(sample.origin.config_epoch, Some(generation.config_epoch));
        assert_eq!(sample.origin.session_epoch, Some(generation.session_epoch));
        // The header event time is never synthesized as a point source timestamp.
        assert_eq!(sample.source_time, None);
    }
    drop(source);
    assert_eq!(pool.used_bytes(), 0);
    Ok(())
}

#[test]
fn actual_early_host_receipt_processed_after_tal_requires_stale_with_values_preserved() -> TestResult
{
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    let pool = Pool::new(128 * 1024)?;
    let mut source = source(generation, &pool)?;
    let base = Instant::now();
    let mut initial = packet(0)?;
    initial.pdu.time_allowed_to_live = 250;
    let Outcome::Plan(plan) = source.plan(
        initial,
        SupervisionReception {
            received_at_ms: elapsed(base, Instant::now())?,
            processed_at_ms: elapsed(base, Instant::now())?,
        },
    )?
    else {
        return Err("baseline plan missing".into());
    };
    let window = plan.window();
    let deadline = base + Duration::from_millis(window.deadline_ms);
    let receipt =
        fixture
            .ingress
            .accept_before(generation, &project(&plan, generation)?, deadline)?;
    assert_eq!(receipt.receipt.accepted_samples, 2);
    assert!(receipt.admitted_no_later_than < deadline);
    thread::sleep(deadline.saturating_duration_since(Instant::now()));
    assert!(pool.used_bytes() > 0);
    let commit = plan.commit(
        Admission {
            window,
            admitted_at_ms: elapsed(base, receipt.admitted_no_later_than)?,
        },
        elapsed(base, Instant::now())?,
    )?;
    assert_eq!(commit.status, Status::Expired);
    assert_eq!(source.status(), Status::Expired);
    stale(&fixture, generation)?;
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("no stale snapshot")?;
    for point in [7, 8] {
        assert_eq!(
            snapshot.telemetry_entries()[&point].sample.freshness,
            Freshness::Stale
        );
        assert_eq!(
            snapshot.telemetry_entries()[&point].sample.value,
            Some(NGValue::Boolean(true))
        );
        assert_eq!(
            snapshot.telemetry_entries()[&point]
                .sample
                .origin
                .source_epoch,
            Some(1)
        );
    }
    assert!(matches!(
        source.plan(
            packet(1)?,
            SupervisionReception {
                received_at_ms: elapsed(base, Instant::now())?,
                processed_at_ms: elapsed(base, Instant::now())?
            }
        )?,
        Outcome::Probing {
            confirmations: 1,
            required: 2
        }
    ));
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("no snapshot")?
            .telemetry_entries()[&7]
            .sample
            .freshness,
        Freshness::Stale
    );
    let Outcome::Plan(plan) = source.plan(
        packet(2)?,
        SupervisionReception {
            received_at_ms: elapsed(base, Instant::now())?,
            processed_at_ms: elapsed(base, Instant::now())?,
        },
    )?
    else {
        return Err("confirmed recovery missing".into());
    };
    let window = plan.window();
    assert_eq!(window.source_epoch, 2);
    let receipt = fixture.ingress.accept_before(
        generation,
        &project(&plan, generation)?,
        base + Duration::from_millis(window.deadline_ms),
    )?;
    assert_eq!(receipt.receipt.accepted_samples, 2);
    plan.commit(
        Admission {
            window,
            admitted_at_ms: elapsed(base, receipt.admitted_no_later_than)?,
        },
        elapsed(base, Instant::now())?,
    )?;
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("no recovered snapshot")?
            .telemetry_entries()[&7]
            .sample
            .origin
            .source_epoch,
        Some(2)
    );
    Ok(())
}

#[test]
fn retired_host_generation_cannot_acknowledge_a_pending_complete_goose_baseline() -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    let pool = Pool::new(128 * 1024)?;
    let mut source = source(generation, &pool)?;
    let Outcome::Plan(plan) = source.plan(
        packet(0)?,
        SupervisionReception {
            received_at_ms: 0,
            processed_at_ms: 0,
        },
    )?
    else {
        return Err("baseline plan missing".into());
    };
    let data = project(&plan, generation)?;
    fixture.phase(Phase::Disconnected);
    fixture.phase(Phase::Connecting);
    assert_ne!(fixture.ingress.generation()?, generation);
    assert!(matches!(
        fixture
            .ingress
            .accept_before(generation, &data, Instant::now() + Duration::from_secs(1)),
        Err(IngressError::ObsoleteGeneration)
    ));
    plan.discard();
    assert_eq!(source.source_epoch(), 0);
    assert_eq!(
        source.invalidation(),
        Some(Invalidation::IncompleteDelivery)
    );
    assert_eq!(pool.used_bytes(), 0);
    assert!(fixture.manager.get_device_snapshot(10).is_none());
    Ok(())
}

#[test]
fn a_lost_waiter_retains_the_candidate_until_the_real_original_host_receipt_is_reclaimed(
) -> TestResult {
    let fixture = Fixture::new(DataType::Boolean, Southward::default())?;
    let generation = fixture.ingress.generation()?;
    let pool = Pool::new(128 * 1024)?;
    let mut source = source(generation, &pool)?;
    let base = Instant::now();
    let Outcome::Plan(plan) = source.plan(
        packet(0)?,
        SupervisionReception {
            received_at_ms: elapsed(base, Instant::now())?,
            processed_at_ms: elapsed(base, Instant::now())?,
        },
    )?
    else {
        return Err("baseline plan missing".into());
    };
    let window = plan.window();
    let receipt = fixture.ingress.accept_before(
        generation,
        &project(&plan, generation)?,
        base + Duration::from_millis(window.deadline_ms),
    )?;
    assert_eq!(receipt.receipt.accepted_samples, 2);
    let candidate_charge = pool.used_bytes();
    drop(plan);
    assert_eq!(source.source_epoch(), 0);
    assert_eq!(source.status(), Status::Recovering);
    assert_eq!(pool.used_bytes(), candidate_charge);
    let plan = source
        .resume_delivery(elapsed(base, Instant::now())?)?
        .ok_or("original receipt owner missing")?;
    assert_eq!(plan.window(), window);
    let commit = plan.commit(
        Admission {
            window,
            admitted_at_ms: elapsed(base, receipt.admitted_no_later_than)?,
        },
        elapsed(base, Instant::now())?,
    )?;
    assert_eq!(commit.status, Status::Active);
    assert_eq!(source.source_epoch(), 1);
    assert_eq!(pool.used_bytes(), candidate_charge);
    let snapshot = fixture
        .manager
        .get_device_snapshot(10)
        .ok_or("missing actual baseline")?;
    assert_eq!(
        snapshot.telemetry_entries()[&7].sample.origin.source_epoch,
        Some(1)
    );
    assert_eq!(
        snapshot.telemetry_entries()[&8].sample.freshness,
        Freshness::Current
    );
    drop(source);
    assert_eq!(pool.used_bytes(), 0);
    Ok(())
}

/// Explicit test catalog policy, independent of frame and retention allowances.
fn binding_limits() -> BindingLimits {
    BindingLimits {
        max_depth: 64,
        max_nodes: 65_536,
        max_bytes: 8 * 1024 * 1024,
    }
}
