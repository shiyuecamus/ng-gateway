//! A polling attempt publishes its whole cross-device disposition atomically via `ArcSwap`.

use super::*;
use crate::{
    commissioning::verification::fixture::Probe, southward::observations::ObservationEvent,
};
use futures::FutureExt;
use ng_gateway_models::commissioning::EvidenceKind;
use ng_gateway_sdk::collection::CollectionOutcome;
use std::{
    io::ErrorKind as StdErrorKind,
    iter, pin,
    sync::atomic::{AtomicBool, Ordering},
};

#[test]
fn handoff_byte_limit() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let budget = &fixture.manager.runtime.retained_memory;
    let before = budget.used_bytes();
    assert!(
        matches!(fixture.manager.subscribe_observations(1, usize::MAX, 1),
        Err(error) if error.kind() == StdErrorKind::OutOfMemory)
    );
    assert_eq!(budget.used_bytes(), before);
    let mut feed = fixture.manager.subscribe_observations(1, 4, 1)?;
    fixture.accept(vec![sample(7, NGValue::Int32(19))])?;
    assert!(matches!(
        feed.recv().now_or_never(),
        Some(Some(ObservationEvent::CoverageGap(1)))
    ));
    assert!(fixture.manager.get_device_snapshot(10).is_some());
    Ok(())
}

#[test]
fn handoff_retirement() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let previous = fixture.ingress.require_state_store()?;
    let mut old = fixture.manager.subscribe_observations(1, 2, 64 * 1024)?;
    assert!(old.recv().now_or_never().is_none());
    fixture.accept(vec![sample(7, NGValue::Int32(19))])?;
    fixture.sync_state_store(&fixture.manager.runtime.retained_memory)?;
    let Some(Some(ObservationEvent::Batch(held))) = old.recv().now_or_never() else {
        return Err("retirement lost the accepted observation".into());
    };
    assert!(matches!(old.recv().now_or_never(), Some(None)));
    let mut current = fixture.manager.subscribe_observations(1, 2, 64 * 1024)?;
    fixture.accept(vec![sample(7, NGValue::Int32(21))])?;
    let Some(Some(ObservationEvent::Batch(new))) = current.recv().now_or_never() else {
        return Err("replacement subscription received no observation".into());
    };
    assert_ne!(held.activation, new.activation);
    assert_eq!(
        held.samples()
            .next()
            .and_then(|(_, _, sample)| sample.value),
        Some(NGValue::Int32(19))
    );
    drop(previous);
    Ok(())
}

fn two_device_plan(fixture: &Fixture) -> DriverResult<Arc<CollectionPlan>> {
    let store = fixture
        .ingress
        .require_state_store()
        .map_err(|_| DriverError::ServiceUnavailable)?;
    let version = store.load_full();
    let meta_7 = version
        .topology
        .point_by_id(7)
        .ok_or_else(|| DriverError::ConfigurationError("missing point 7 slot".into()))?;
    let meta_9 = version
        .topology
        .point_by_id(9)
        .ok_or_else(|| DriverError::ConfigurationError("missing point 9 slot".into()))?;
    CollectionPlan::new(
        [
            CollectionPointSpec {
                device_id: 10,
                point_id: 7,
                key: meta_7.key,
                scope: meta_7.fixed_scope(),
                point_key: "point-7",
                kind: DataPointType::Telemetry,
            },
            CollectionPointSpec {
                device_id: 11,
                point_id: 9,
                key: meta_9.key,
                scope: meta_9.fixed_scope(),
                point_key: "point-9",
                kind: DataPointType::Telemetry,
            },
        ]
        .into_iter(),
        fixture.manager.runtime.pending_ingress.sdk().clone(),
    )
}

fn observed_pair(context: &CollectionContext) -> DriverResult<CollectionOutcome> {
    let mut output =
        CollectionOutput::new(context, [(10, "device"), (11, "other")].into_iter(), 0)?;
    for id in [7, 9] {
        output.project(id, 0, |point| {
            Ok(Some(PointSample::observed(
                point.point_id,
                Arc::clone(&point.point_key),
                NGValue::Int32(90),
                Utc::now(),
            )))
        })?;
    }
    output.finish(Utc::now())
}

fn seed_pair(fixture: &Fixture) -> Result<(), IngressError> {
    fixture.ingress.accept(
        fixture.ingress.generation()?,
        &[
            NorthwardData::Telemetry(TelemetryData::new(
                10,
                "device",
                vec![sample(7, NGValue::Int32(17))],
            )),
            NorthwardData::Telemetry(TelemetryData::new(
                11,
                "other",
                vec![sample(9, NGValue::Int32(19))],
            )),
        ],
    )?;
    Ok(())
}

#[test]
fn queued_polling_publication_rechecks_its_deadline_and_cancellation() -> Result<(), Box<dyn Error>>
{
    for cancel in [false, true] {
        let fixture = Fixture::new(DataType::Int32, Southward::default())?;
        fixture.register_second_device()?;
        let store = fixture.ingress.require_state_store()?;
        let mut probe = Probe::attach(&store, &ByteBudget::try_new(65536)?, 2, vec![7])?;
        let budget = if cancel {
            Duration::from_secs(10)
        } else {
            Duration::from_millis(250)
        };
        let deadline = Instant::now() + budget;
        let cancellation = CancellationToken::new();
        let attempt = fixture.ingress.begin_collection(
            fixture.ingress.generation()?,
            fixture
                .ingress
                .bind_collection(two_device_plan(&fixture)?)?,
            deadline,
            cancellation.clone(),
        )?;
        let outcome = observed_pair(attempt.context())?;
        let held_session = fixture
            .ingress
            .session
            .lock()
            .map_err(|_| "poisoned session")?;
        let (started_tx, started_rx) = mpsc::channel();
        let writer = thread::spawn(move || {
            let _ = started_tx.send(());
            attempt.finish(outcome)
        });
        started_rx.recv_timeout(Duration::from_secs(2))?;
        thread::sleep(Duration::from_millis(20));
        if cancel {
            cancellation.cancel();
        } else {
            thread::sleep(
                deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(10),
            );
        }
        drop(held_session);
        let result = writer.join().map_err(|_| "polling writer panicked")?;
        assert!(
            matches!(result, Err(IngressError::CollectionExpired)),
            "late result: {result:?}, cancel={cancel}"
        );
        assert!(fixture.manager.get_device_snapshot(10).is_none());
        assert!(fixture.manager.get_device_snapshot(11).is_none());
        assert_eq!(probe.close(&store), 0);
        assert!(probe.facts()?.is_empty());
    }
    Ok(())
}

#[test]
fn reader_holding_prior_version_never_blocks_concurrent_publication() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.accept(vec![sample(7, NGValue::Int32(11))])?;
    let store = fixture.ingress.require_state_store()?;
    let pinned_old = store.load_full();
    let baseline_mem = fixture.manager.runtime.retained_memory.used_bytes();

    let attempt = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture.ingress.bind_collection(
            fixture.coverage(fixture.manager.runtime.pending_ingress.sdk().clone())?,
        )?,
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )?;
    let mut output = CollectionOutput::new(attempt.context(), iter::once((10, "device")), 0)?;
    output.project(7, 0, |point| {
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::Int32(71),
            Utc::now(),
        )))
    })?;
    let outcome = output.finish(Utc::now())?;
    let (send, receive) = mpsc::channel();
    let writer = thread::spawn(move || send.send(attempt.finish(outcome)));
    let reported = receive.recv_timeout(Duration::from_secs(2));
    writer.join().map_err(|_| "polling writer panicked")??;
    let receipt = reported??;
    assert_eq!(receipt.accepted_samples, 1);

    // Pinned old version stays intact and billed in retained memory while live state advanced.
    assert_eq!(
        pinned_old
            .slot_by_point_id(7)
            .and_then(|view| view.slot.value.to_ng_value()),
        Some(NGValue::Int32(11))
    );
    assert!(
        fixture.manager.runtime.retained_memory.used_bytes() > baseline_mem,
        "pinned old CoW version must stay billed until reader releases it"
    );
    assert_eq!(
        fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("missing updated snapshot")?
            .telemetry_entries()[&7]
            .sample
            .value,
        Some(NGValue::Int32(71))
    );
    drop(pinned_old);
    assert_eq!(
        fixture.manager.runtime.retained_memory.used_bytes(),
        baseline_mem,
        "dropping old CoW version must return physical memory to steady baseline"
    );
    Ok(())
}

#[test]
fn abandoned_attempt_publishes_one_group_of_stale_points() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.register_second_device()?;
    seed_pair(&fixture)?;
    let attempt = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture
            .ingress
            .bind_collection(two_device_plan(&fixture)?)?,
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )?;
    let store = fixture.ingress.require_state_store()?;
    let stop_reader = Arc::new(AtomicBool::new(false));
    let saw_mixed = Arc::new(AtomicBool::new(false));
    let reader_store = Arc::clone(&store);
    let reader_stop = Arc::clone(&stop_reader);
    let reader_mixed = Arc::clone(&saw_mixed);

    // Consume the seed's permit and register two real forwarder waiters.
    assert!(fixture.ingress.bus.notified().now_or_never().is_some());
    let mut first_wake = pin::pin!(fixture.ingress.bus.notified());
    let mut second_wake = pin::pin!(fixture.ingress.bus.notified());
    assert!(first_wake.as_mut().now_or_never().is_none());
    assert!(second_wake.as_mut().now_or_never().is_none());

    let reader = thread::spawn(move || {
        while !reader_stop.load(Ordering::Acquire) {
            let version = reader_store.load();
            let f1 = version
                .slot_by_point_id(7)
                .map(|v| v.slot.flags.freshness());
            let f2 = version
                .slot_by_point_id(9)
                .map(|v| v.slot.flags.freshness());
            if f1 != f2 {
                reader_mixed.store(true, Ordering::Release);
            }
            thread::yield_now();
        }
    });

    let writer = thread::spawn(move || drop(attempt));
    writer.join().map_err(|_| "polling writer panicked")?;
    stop_reader.store(true, Ordering::Release);
    reader.join().map_err(|_| "reader panicked")?;

    let wakes = [
        first_wake.as_mut().now_or_never(),
        second_wake.as_mut().now_or_never(),
    ];
    assert_eq!(
        wakes.into_iter().flatten().count(),
        1,
        "only the complete failed group wakes the forwarder"
    );
    assert!(
        !saw_mixed.load(Ordering::Acquire),
        "lock-free reader observed mixed stale and current across one abandoned attempt"
    );
    for (device, point, value) in [(10, 7, 17), (11, 9, 19)] {
        let snapshot = fixture
            .manager
            .get_device_snapshot(device)
            .ok_or("missing device")?;
        assert_eq!(
            snapshot.telemetry_entries()[&point].sample.value,
            Some(NGValue::Int32(value))
        );
        assert_eq!(
            snapshot.telemetry_entries()[&point].sample.freshness,
            Freshness::Stale
        );
    }
    Ok(())
}

#[test]
fn exhausted_revision_retires_authority_without_publishing_a_stale_prefix(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.register_second_device()?;
    seed_pair(&fixture)?;
    let plan = fixture
        .ingress
        .bind_collection(two_device_plan(&fixture)?)?;
    let attempt = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        plan,
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )?;
    let authority = attempt.context().identity();
    fixture
        .ingress
        .require_state_store()?
        .set_slot_revision(9, u64::MAX)?;
    assert!(fixture.ingress.bus.notified().now_or_never().is_some());
    drop(attempt);
    assert!(fixture.ingress.bus.notified().now_or_never().is_none());
    let session = fixture
        .ingress
        .session
        .lock()
        .map_err(|_| "poisoned session")?;
    for (device, point) in [(10, 7), (11, 9)] {
        let local = fixture
            .ingress
            .require_state_store()?
            .load()
            .topology
            .local_slot_by_id(point)
            .ok_or("registered point")?;
        assert!(!session.collections.is_current(local, authority.attempt));
        let snapshot = fixture
            .manager
            .get_device_snapshot(device)
            .ok_or("missing device")?;
        assert_eq!(
            snapshot.telemetry_entries()[&point].sample.freshness,
            Freshness::Current
        );
    }
    Ok(())
}

#[test]
fn retired_session_completion_cannot_stale_new_session_snapshots() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.register_second_device()?;
    let attempt = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture
            .ingress
            .bind_collection(two_device_plan(&fixture)?)?,
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )?;
    let outcome = observed_pair(attempt.context())?;
    let (release, ready) = mpsc::channel::<()>();
    let worker = thread::spawn(move || {
        ready.recv().map_err(|_| IngressError::Unavailable)?;
        attempt.finish(outcome)
    });
    fixture.phase(Phase::Reconnecting);
    fixture.phase(Phase::Connecting);
    seed_pair(&fixture)?;
    assert!(fixture.ingress.bus.notified().now_or_never().is_some());
    release.send(())?;
    assert!(matches!(
        worker.join().map_err(|_| "obsolete worker panicked")?,
        Err(IngressError::ObsoleteGeneration)
    ));
    assert!(fixture.ingress.bus.notified().now_or_never().is_none());
    for (device, point, value) in [(10, 7, 17), (11, 9, 19)] {
        let snapshot = fixture
            .manager
            .get_device_snapshot(device)
            .ok_or("missing seeded device")?;
        assert_eq!(
            snapshot.telemetry_entries()[&point].sample.value,
            Some(NGValue::Int32(value))
        );
        assert_eq!(
            snapshot.telemetry_entries()[&point].sample.freshness,
            Freshness::Current
        );
    }
    Ok(())
}

#[test]
fn admitted_pair_can_finish_after_its_deadline_and_cancellation() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.register_second_device()?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let cancel = CancellationToken::new();
    let attempt = fixture.ingress.begin_collection(
        fixture.ingress.generation()?,
        fixture
            .ingress
            .bind_collection(two_device_plan(&fixture)?)?,
        deadline,
        cancel.clone(),
    )?;
    let outcome = observed_pair(attempt.context())?;
    let observation = PendingRead::register(&fixture)?;
    let writer = thread::spawn(move || attempt.finish(outcome));
    let release = observation.accepted(&[(10, 7), (11, 9)])?;
    cancel.cancel();
    thread::sleep(deadline.saturating_duration_since(Instant::now()));
    release.send(())?;
    let receipt = writer.join().map_err(|_| "polling writer panicked")??;
    assert_eq!(receipt.accepted_samples, 2);
    for (device, point) in [(10, 7), (11, 9)] {
        let snapshot = fixture
            .manager
            .get_device_snapshot(device)
            .ok_or("missing committed device")?;
        assert_eq!(
            snapshot.telemetry_entries()[&point].sample.value,
            Some(NGValue::Int32(90))
        );
        assert_eq!(
            snapshot.telemetry_entries()[&point].sample.freshness,
            Freshness::Current
        );
    }
    Ok(())
}

#[test]
fn verification_retains_only_the_first_and_first_good_after_the_boundary(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let store = fixture.ingress.require_state_store()?;
    let mut current = sample(7, NGValue::Int32(7));
    fixture.accept(vec![current.clone()])?;
    let mut subscription = fixture.manager.subscribe_observations(1, 4, 64 * 1024)?;
    let budget = ByteBudget::try_new(65536)?;
    let start = budget.used_bytes();
    let mut proof = Probe::attach(&store, &budget, 2, vec![7])?;
    assert!(proof.facts()?.is_empty());
    for (quality, test) in [
        (QualityValidity::Invalid, false),
        (QualityValidity::Good, true),
        (QualityValidity::Good, false),
        (QualityValidity::Good, false),
    ] {
        current.source_quality.validity = quality;
        current.source_quality.test = Some(test);
        fixture.accept(vec![current.clone()])?;
        assert!(matches!(
            subscription.recv().now_or_never(),
            Some(Some(ObservationEvent::Batch(_)))
        ));
    }
    assert_eq!(proof.close(&store), 0);
    let facts = proof.facts()?;
    let [first, qualified] = facts.as_slice() else {
        return Err("expected two distinct observations".into());
    };
    assert_eq!(first.kind, EvidenceKind::First);
    assert!(!first.qualified);
    assert!(qualified.qualified);
    assert_eq!(qualified.kind, EvidenceKind::Qualified);
    assert_eq!(
        serde_json::from_str::<Value>(first.fact.get())?["observation"],
        "2"
    );
    assert_eq!(
        serde_json::from_str::<Value>(qualified.fact.get())?["observation"],
        "4"
    );
    assert!(
        budget.used_bytes() > start,
        "receiver must retain its mailbox"
    );
    drop(proof);
    assert_eq!(budget.used_bytes(), start);
    Ok(())
}

#[test]
fn verification_packs_distinct_commits_and_detaches_sparse_pages_without_waiting(
) -> Result<(), Box<dyn Error>> {
    for sparse in [true, false] {
        let fixture = Fixture::new(DataType::Int32, Southward::default())?;
        let store = fixture.ingress.require_state_store()?;
        let budget = ByteBudget::try_new(65536)?;
        let before = budget.used_bytes();
        let mut probe = Probe::attach(&store, &budget, 1, vec![7, 8])?;
        let mut facts = Vec::new();
        for id in [7, 8] {
            let mut current = sample(id, NGValue::Int32(id * 10));
            current.source_quality.validity = QualityValidity::Good;
            fixture.accept(vec![current])?;
            if sparse {
                let page = probe.facts()?;
                assert_eq!(page.len(), 1);
                facts.extend(page);
            }
        }
        // Without an intervening read, both registrations must occupy one permit.
        assert_eq!(probe.close(&store), 0);
        facts.extend(probe.facts()?);
        let [a, b] = facts.as_slice() else {
            return Err("expected both original notifications".into());
        };
        assert_eq!((a.point_id, b.point_id), (7, 8));
        let first = serde_json::from_str::<Value>(a.fact.get())?;
        let second = serde_json::from_str::<Value>(b.fact.get())?;
        assert_ne!(first["version"], second["version"]);
        assert_eq!(
            (first["ordinal"].as_u64(), second["ordinal"].as_u64()),
            (Some(0), Some(0))
        );
        assert!(a.qualified && b.qualified);
        drop(probe);
        assert_eq!(budget.used_bytes(), before);
    }
    Ok(())
}

#[test]
fn verification_drops_a_full_tail_or_a_byte_refusal_without_refusing_production(
) -> Result<(), Box<dyn Error>> {
    for force_bytes in [false, true] {
        let fixture = Fixture::new(DataType::Int32, Southward::default())?;
        let store = fixture.ingress.require_state_store()?;
        let budget = ByteBudget::try_new(65536)?;
        let before = budget.used_bytes();
        let mut proof = Probe::attach(&store, &budget, 1, vec![7])?;
        let retained = if force_bytes {
            Some(
                budget
                    .reserve(budget.limit() - budget.used_bytes())
                    .ok_or("test credit")?,
            )
        } else {
            None
        };
        fixture.accept(vec![sample(7, NGValue::Int32(19))])?;
        let mut good = sample(7, NGValue::Int32(29));
        good.source_quality.validity = QualityValidity::Good;
        fixture.accept(vec![good])?;
        assert_eq!(proof.close(&store), if force_bytes { 2 } else { 1 });
        assert_eq!(proof.facts()?.len(), usize::from(!force_bytes));
        drop(retained);
        assert!(budget.used_bytes() > before);
        drop(proof);
        assert_eq!(budget.used_bytes(), before);
        let snapshot = fixture
            .manager
            .get_device_snapshot(10)
            .ok_or("no formal sample")?;
        assert_eq!(
            snapshot.telemetry_entries()[&7].sample.value,
            Some(NGValue::Int32(29))
        );
    }
    Ok(())
}
