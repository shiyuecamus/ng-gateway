//! A polling attempt publishes its whole disposition at the channel's snapshot gate.

use super::*;
use dashmap::try_result::TryResult;
use futures::FutureExt;
use ng_gateway_sdk::collection::CollectionOutcome;
use std::{iter, pin};

fn two_device_plan(fixture: &Fixture) -> DriverResult<Arc<CollectionPlan>> {
    CollectionPlan::new(
        [
            CollectionPointSpec {
                device_id: 10,
                point_id: 7,
                point_key: "point-7",
                kind: DataPointType::Telemetry,
            },
            CollectionPointSpec {
                device_id: 11,
                point_id: 9,
                point_key: "point-9",
                kind: DataPointType::Telemetry,
            },
        ]
        .into_iter(),
        fixture.manager.runtime.pending_ingress.sdk().clone(),
    )
}

/// Wait for the actual queued writer, so interruption occurs after preparation.
fn wait_for_writer(ingress: &ChannelSampleIngress, until: Instant) -> bool {
    while Instant::now() < until {
        if ingress.snapshot_group_gate.try_read().is_none() {
            return true;
        }
        thread::yield_now();
    }
    false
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
        let budget = if cancel {
            Duration::from_secs(10)
        } else {
            Duration::from_millis(750)
        };
        let deadline = Instant::now() + budget;
        let cancellation = CancellationToken::new();
        let attempt = fixture.ingress.begin_collection(
            two_device_plan(&fixture)?,
            deadline,
            cancellation.clone(),
        )?;
        let outcome = observed_pair(attempt.context())?;
        let read = fixture.ingress.snapshot_group_gate.read();
        let writer = thread::spawn(move || attempt.finish(outcome));
        let queued = wait_for_writer(&fixture.ingress, deadline);
        if cancel {
            cancellation.cancel();
        } else {
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
        }
        drop(read);
        let result = writer.join().map_err(|_| "polling writer panicked")?;
        assert!(queued, "polling result never reached the publication gate");
        assert!(
            matches!(result, Err(IngressError::CollectionExpired)),
            "late result: {result:?}, cancel={cancel}"
        );
        assert!(fixture.manager.get_device_snapshot(10).is_none());
        assert!(fixture.manager.get_device_snapshot(11).is_none());
    }
    Ok(())
}

#[test]
fn one_device_poll_publishes_on_its_shard_without_waiting_for_the_group(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    let attempt = fixture.ingress.begin_collection(
        coverage(fixture.manager.runtime.pending_ingress.sdk().clone())?,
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
    let group = fixture.ingress.snapshot_group_gate.read();
    let (send, receive) = mpsc::channel();
    let writer = thread::spawn(move || send.send(attempt.finish(outcome)));
    let reported = receive.recv_timeout(Duration::from_secs(2));
    drop(group);
    writer.join().map_err(|_| "polling writer panicked")??;
    let receipt = reported??;
    assert_eq!(receipt.accepted_samples, 1);
    Ok(())
}

#[test]
fn abandoned_attempt_publishes_one_group_of_stale_points() -> Result<(), Box<dyn Error>> {
    // DashMap randomizes the shard assignment. Select disjoint shards so the
    // second device can be held while the first remains independently readable.
    for _ in 0..32 {
        let fixture = Fixture::new(DataType::Int32, Southward::default())?;
        fixture.register_second_device()?;
        seed_pair(&fixture)?;
        let attempt = fixture.ingress.begin_collection(
            two_device_plan(&fixture)?,
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )?;
        let group = fixture.ingress.snapshot_group_gate.read();
        let snapshots = &fixture.manager.runtime.device_snapshots;
        let second = snapshots.get(&11).ok_or("second device missing")?;
        if !matches!(snapshots.try_get_mut(&10), TryResult::Present(_)) {
            continue;
        }
        // Consume the seed's permit and register two real forwarder waiters.
        assert!(fixture.ingress.bus.notified().now_or_never().is_some());
        let mut first_wake = pin::pin!(fixture.ingress.bus.notified());
        let mut second_wake = pin::pin!(fixture.ingress.bus.notified());
        assert!(first_wake.as_mut().now_or_never().is_none());
        assert!(second_wake.as_mut().now_or_never().is_none());
        let writer = thread::spawn(move || drop(attempt));
        let end = Instant::now() + Duration::from_secs(2);
        let mut mixed = false;
        let mut queued = false;
        while Instant::now() < end {
            let first = snapshots.get(&10).ok_or("first device missing")?;
            mixed = first.telemetry[&7].sample.freshness == Freshness::Stale
                && second.telemetry[&9].sample.freshness == Freshness::Current;
            queued = fixture.ingress.snapshot_group_gate.try_read().is_none();
            if mixed || queued {
                break;
            }
            thread::yield_now();
        }
        drop(second);
        drop(group);
        writer.join().map_err(|_| "polling writer panicked")?;
        let wakes = [
            first_wake.as_mut().now_or_never(),
            second_wake.as_mut().now_or_never(),
        ];
        assert_eq!(
            wakes.into_iter().flatten().count(),
            1,
            "only the complete failed group wakes the forwarder"
        );
        assert!(!mixed, "read stale and current for one abandoned attempt");
        assert!(
            queued,
            "failure publication never waited for the snapshot reader"
        );
        for (device, point, value) in [(10, 7, 17), (11, 9, 19)] {
            let snapshot = snapshots.get(&device).ok_or("missing device")?;
            assert_eq!(
                snapshot.telemetry[&point].sample.value,
                Some(NGValue::Int32(value))
            );
            assert_eq!(
                snapshot.telemetry[&point].sample.freshness,
                Freshness::Stale
            );
        }
        return Ok(());
    }
    Err("could not select two independent snapshot shards".into())
}

#[test]
fn exhausted_revision_retires_authority_without_publishing_a_stale_prefix(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::Int32, Southward::default())?;
    fixture.register_second_device()?;
    seed_pair(&fixture)?;
    let plan = two_device_plan(&fixture)?;
    let attempt = fixture.ingress.begin_collection(
        plan,
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )?;
    let authority = attempt.context().identity();
    {
        let mut device = fixture
            .manager
            .runtime
            .device_snapshots
            .get_mut(&11)
            .ok_or("missing device")?;
        device
            .telemetry
            .get_mut(&9)
            .ok_or("missing point")?
            .revision = u64::MAX;
    }
    assert!(fixture.ingress.bus.notified().now_or_never().is_some());
    drop(attempt);
    assert!(fixture.ingress.bus.notified().now_or_never().is_none());
    let session = fixture
        .ingress
        .session
        .lock()
        .map_err(|_| "poisoned session")?;
    for (device, point) in [(10, 7), (11, 9)] {
        assert!(!session.collections.is_current(point, authority.attempt));
        let snapshot = fixture
            .manager
            .runtime
            .device_snapshots
            .get(&device)
            .ok_or("missing device")?;
        assert_eq!(
            snapshot.telemetry[&point].sample.freshness,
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
        two_device_plan(&fixture)?,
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
            snapshot.telemetry[&point].sample.value,
            Some(NGValue::Int32(value))
        );
        assert_eq!(
            snapshot.telemetry[&point].sample.freshness,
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
    let attempt =
        fixture
            .ingress
            .begin_collection(two_device_plan(&fixture)?, deadline, cancel.clone())?;
    let outcome = observed_pair(attempt.context())?;
    let pause = Arc::new(CommitPause::new());
    fixture
        .ingress
        .commit_pause
        .set(Arc::clone(&pause))
        .map_err(|_| "commit pause already attached")?;
    let writer = thread::spawn(move || attempt.finish(outcome));
    pause.entered.wait();
    cancel.cancel();
    thread::sleep(deadline.saturating_duration_since(Instant::now()));
    pause.release.wait();
    let receipt = writer.join().map_err(|_| "polling writer panicked")??;
    assert_eq!(receipt.accepted_samples, 2);
    for (device, point) in [(10, 7), (11, 9)] {
        let snapshot = fixture
            .manager
            .get_device_snapshot(device)
            .ok_or("missing committed device")?;
        assert_eq!(
            snapshot.telemetry[&point].sample.value,
            Some(NGValue::Int32(90))
        );
        assert_eq!(
            snapshot.telemetry[&point].sample.freshness,
            Freshness::Current
        );
    }
    Ok(())
}
