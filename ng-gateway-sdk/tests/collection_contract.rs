use chrono::Utc;
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    key::{PointKey, SnapshotScope},
    sample::PointSample,
    value::NGValue,
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{
        output::CollectionOutput,
        plan::{CollectionPlan, CollectionPointSpec},
        CollectionContext, CollectionIdentity, CollectionPoint, PointCollectionStatus,
    },
    error::DriverError,
    ingress::IngressGeneration,
    southward::types::DataPointType,
};

use std::{
    error::Error,
    iter, mem,
    num::NonZeroU32,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

fn context(deadline: Instant) -> Result<CollectionContext, DriverError> {
    CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::from_raw(2).expect("nonzero test epoch"),
            },
            attempt: 3,
        },
        CollectionPlan::new(
            ([CollectionPoint {
                device_id: 10,
                point_id: 7,
                key: PointKey::new(0, NonZeroU32::MIN),
                scope: SnapshotScope::Telemetry,
                point_key: Arc::from("value"),
                kind: DataPointType::Telemetry,
            }])
            .iter()
            .map(CollectionPointSpec::from),
            {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(
                    root.checked_add(16 * 1024 * 1024)
                        .expect("test quota total"),
                )
                .expect("test budget admission")
            },
        )?,
        deadline,
        CancellationToken::new(),
    )
}

#[test]
fn retained_results_share_a_budget_until_their_owner_is_dropped() -> Result<(), Box<dyn Error>> {
    let root47 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root47.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    let base = context(Instant::now() + Duration::from_secs(1))?;
    let context = CollectionContext::new(
        base.identity(),
        CollectionPlan::new(
            base.expected().iter().map(CollectionPointSpec::from),
            budget.clone(),
        )?,
        base.deadline(),
        CancellationToken::new(),
    )?;
    // Both coverage and cancellation remain owned while this context is alive.
    let metadata = budget.used_bytes();
    assert!(
        metadata
            > context.plan().retained_bytes() + ByteBudget::control_bytes().expect("root layout")
    );
    let allocations = AtomicUsize::new(0);
    let payload = || {
        let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
        output.project(7, 2048 + 4 * mem::size_of::<usize>(), |point| {
            allocations.fetch_add(1, Ordering::Relaxed);
            Ok(Some(PointSample::observed(
                point.point_id,
                Arc::clone(&point.point_key),
                NGValue::Binary(vec![0u8; 2048].into()),
                Utc::now(),
            )))
        })?;
        output.finish(Utc::now())
    };
    let first = payload()?;
    assert!(budget.used_bytes() > 2048 + ByteBudget::control_bytes().expect("root layout"));
    assert!(matches!(
        payload(),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert_eq!(allocations.load(Ordering::Relaxed), 1);
    drop(first);
    assert_eq!(budget.used_bytes(), metadata);
    let next = payload()?;
    assert_eq!(allocations.load(Ordering::Relaxed), 2);
    drop(next);
    assert_eq!(budget.used_bytes(), metadata);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn pending_ingress_lease_growth_is_shared_and_released_exactly() -> Result<(), Box<dyn Error>> {
    let root48 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root48.checked_add(100).expect("test quota total"))
        .expect("test budget admission");
    let mut first = budget.reserve(40).ok_or("first budget lease denied")?;
    let second = budget.reserve(50).ok_or("second budget lease denied")?;
    assert_eq!(budget.used_bytes(), 90 + root48);
    assert!(!first.grow(11));
    assert_eq!(first.bytes(), 40);
    assert_eq!(budget.used_bytes(), 90 + root48);
    assert!(first.grow(10));
    assert_eq!(budget.used_bytes(), 100 + root48);
    assert!(budget.reserve(1).is_none());
    drop(second);
    assert_eq!(budget.used_bytes(), 50 + root48);
    drop(first);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn missing_points_are_explicit_and_output_permits_survive_driver_return(
) -> Result<(), Box<dyn Error>> {
    let context = context(Instant::now() + Duration::from_secs(1))?;
    let missing =
        CollectionOutput::new(&context, iter::once((10, "device")), 0)?.finish(Utc::now())?;
    assert_eq!(missing.coverage()[0].status, PointCollectionStatus::Missing);
    let quota = Arc::new(Semaphore::new(1));
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 1)?
        .with_permit(Arc::clone(&quota).try_acquire_owned()?)?;
    output.project(7, 0, |point| {
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::UInt16(42),
            Utc::now(),
        )))
    })?;
    assert_eq!(quota.available_permits(), 0);
    let outcome = output.finish(Utc::now())?;
    assert_eq!(
        outcome.coverage()[0].status,
        PointCollectionStatus::Observed
    );
    assert_eq!(outcome.data().len(), 1);
    assert_eq!(quota.available_permits(), 0);
    drop(outcome);
    assert_eq!(quota.available_permits(), 1);
    Ok(())
}

#[test]
fn unplanned_and_duplicate_results_are_rejected_before_their_factories_run(
) -> Result<(), Box<dyn Error>> {
    let context = context(Instant::now() + Duration::from_secs(1))?;
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
    let called = AtomicBool::new(false);
    assert!(matches!(
        output.project(8, 0, |_| {
            called.store(true, Ordering::Relaxed);
            Ok(None)
        }),
        Err(DriverError::ValidationError(_))
    ));
    assert!(!called.load(Ordering::Relaxed));
    output.project(7, 0, |point| {
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::UInt16(42),
            Utc::now(),
        )))
    })?;
    assert!(matches!(
        output.project(7, 0, |_| {
            called.store(true, Ordering::Relaxed);
            Ok(None)
        }),
        Err(DriverError::ValidationError(_))
    ));
    assert!(!called.load(Ordering::Relaxed));
    Ok(())
}

#[tokio::test]
async fn expired_or_cancelled_work_is_never_polled() -> Result<(), Box<dyn Error>> {
    let polled = AtomicBool::new(false);
    let expired = context(Instant::now())?;
    assert!(matches!(
        expired
            .run(async {
                polled.store(true, Ordering::Relaxed);
                Ok(())
            })
            .await,
        Err(DriverError::Timeout(_))
    ));
    let cancelled = context(Instant::now() + Duration::from_secs(1))?;
    cancelled.cancellation().cancel();
    assert!(cancelled
        .run(async {
            polled.store(true, Ordering::Relaxed);
            Ok(())
        })
        .await
        .is_err());
    assert!(!polled.load(Ordering::Relaxed));
    Ok(())
}

#[tokio::test]
async fn completion_after_a_non_yielding_decode_does_not_extend_the_deadline(
) -> Result<(), Box<dyn Error>> {
    let context = context(Instant::now() + Duration::from_millis(10))?;
    let result = context
        .run(async {
            // Model a bounded but non-yielding protocol decode that crosses its deadline.
            thread::sleep(Duration::from_millis(20));
            Ok(())
        })
        .await;
    assert!(matches!(result, Err(DriverError::Timeout(_))));
    Ok(())
}

/// Queued expected coverage cannot retain variable metadata outside the shared domain.
#[test]
fn zero_pending_budget_cannot_admit_expected_coverage_metadata() -> Result<(), Box<dyn Error>> {
    let base = context(Instant::now() + Duration::from_secs(1))?;
    let root49 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root49.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let result = CollectionPlan::new(
        base.expected().iter().map(CollectionPointSpec::from),
        budget.clone(),
    );
    assert!(
        matches!(result, Err(DriverError::ResourceExhausted { .. })),
        "zero pending capacity still authorized owned collection coverage metadata: {result:?}"
    );
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Cloned native requests and final outcomes share one admitted expected-point owner.
#[test]
fn coverage_metadata_admission_survives_context_clones_and_result_transfer(
) -> Result<(), Box<dyn Error>> {
    let base = context(Instant::now() + Duration::from_secs(1))?;
    let root50 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root50.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    let plan = CollectionPlan::new(
        base.expected().iter().map(CollectionPointSpec::from),
        budget.clone(),
    )?;
    let metadata = budget.used_bytes();
    assert!(
        metadata > ByteBudget::control_bytes().expect("root layout"),
        "collection coverage had no actual metadata admission owner"
    );
    let original = CollectionContext::new(
        base.identity(),
        plan,
        base.deadline(),
        CancellationToken::new(),
    )?;
    let context_charge = budget.used_bytes();
    assert!(
        context_charge > metadata,
        "the independent cancellation scope had no admission owner"
    );
    let queued = original.clone();
    assert_eq!(
        budget.used_bytes(),
        context_charge,
        "context cloning charged the same metadata twice"
    );
    drop(original);
    assert_eq!(budget.used_bytes(), context_charge);
    let mut output = CollectionOutput::new(&queued, iter::once((10, "device")), 0)?;
    output.project(7, 0, |point| {
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::Int32(42),
            Utc::now(),
        )))
    })?;
    let outcome = output.finish(Utc::now())?;
    drop(queued);
    assert_eq!(
        budget.used_bytes(),
        metadata
            .checked_add(outcome.retained_bytes())
            .ok_or("fixture retained charge overflow")?,
        "only the completed context retires; exact plan and output credit remain"
    );
    assert_eq!(
        outcome.coverage()[0].status,
        PointCollectionStatus::Observed
    );
    drop(outcome);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
