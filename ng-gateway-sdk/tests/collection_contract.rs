use ng_gateway_sdk::{
    collection::{
        CollectionContext, CollectionIdentity, CollectionOutcome, CollectionPoint,
        PointCollectionStatus,
    },
    error::DriverError,
    ingress::{IngressGeneration, PendingIngressBudget},
    northward::{model::TelemetryData, NorthwardData},
    sample::PointSample,
    southward::types::DataPointType,
    value::NGValue,
};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

fn context(deadline: Instant) -> Result<CollectionContext, DriverError> {
    CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 2,
            },
            attempt: 3,
        },
        Arc::from([CollectionPoint {
            device_id: 10,
            point_id: 7,
            point_key: Arc::from("value"),
            kind: DataPointType::Telemetry,
        }]),
        deadline,
        CancellationToken::new(),
        Arc::new(ng_gateway_sdk::ingress::PendingIngressBudget::new(
            16 * 1024 * 1024,
        )),
    )
}

#[test]
fn retained_results_share_a_budget_until_their_owner_is_dropped() -> Result<(), Box<dyn Error>> {
    let budget = Arc::new(PendingIngressBudget::new(4096));
    let base = context(Instant::now() + Duration::from_secs(1))?;
    let context = CollectionContext::new(
        base.identity(),
        Arc::from(base.expected()),
        base.deadline(),
        base.cancellation().clone(),
        Arc::clone(&budget),
    )?;
    let payload = || {
        NorthwardData::Telemetry(TelemetryData::new(
            10,
            "device",
            vec![PointSample::observed(
                7,
                Arc::from("value"),
                NGValue::Binary(vec![0u8; 2048].into()),
                chrono::Utc::now(),
            )],
        ))
    };
    let first = CollectionOutcome::from_data(&context, vec![payload()])?;
    assert!(budget.used_bytes() > 2048);
    assert!(matches!(
        CollectionOutcome::from_data(&context, vec![payload()]),
        Err(DriverError::ResourceExhausted { .. })
    ));
    drop(first);
    assert_eq!(budget.used_bytes(), 0);
    let next = CollectionOutcome::from_data(&context, vec![payload()])?;
    drop(next);
    assert_eq!(budget.used_bytes(), 0);
    Ok(())
}

#[test]
fn pending_ingress_lease_growth_is_shared_and_released_exactly() -> Result<(), Box<dyn Error>> {
    let budget = Arc::new(PendingIngressBudget::new(100));
    let mut first = budget.reserve(40).ok_or("first budget lease denied")?;
    let second = budget.reserve(50).ok_or("second budget lease denied")?;
    assert_eq!(budget.used_bytes(), 90);
    assert!(!first.grow(11));
    assert_eq!(first.bytes(), 40);
    assert_eq!(budget.used_bytes(), 90);
    assert!(first.grow(10));
    assert_eq!(budget.used_bytes(), 100);
    assert!(budget.reserve(1).is_none());
    drop(second);
    assert_eq!(budget.used_bytes(), 50);
    drop(first);
    assert_eq!(budget.used_bytes(), 0);
    Ok(())
}

fn data(id: i32) -> NorthwardData {
    NorthwardData::Telemetry(TelemetryData::new(
        10,
        "device",
        vec![PointSample::observed(
            id,
            Arc::from("value"),
            NGValue::UInt16(42),
            chrono::Utc::now(),
        )],
    ))
}

#[test]
fn missing_points_are_explicit_and_output_permits_survive_driver_return(
) -> Result<(), Box<dyn Error>> {
    let context = context(Instant::now() + Duration::from_secs(1))?;
    let missing = CollectionOutcome::from_data(&context, Vec::new())?;
    assert_eq!(missing.coverage()[0].status, PointCollectionStatus::Missing);
    let quota = Arc::new(Semaphore::new(1));
    let mut outcome = CollectionOutcome::from_data(&context, vec![data(7)])?;
    outcome.retain_permit(Arc::clone(&quota).try_acquire_owned()?);
    assert_eq!(
        outcome.coverage()[0].status,
        PointCollectionStatus::Observed
    );
    assert_eq!(quota.available_permits(), 0);
    assert_eq!(outcome.data().len(), 1);
    assert_eq!(quota.available_permits(), 0);
    drop(outcome);
    assert_eq!(quota.available_permits(), 1);
    Ok(())
}

#[test]
fn unplanned_and_duplicate_results_are_rejected() -> Result<(), Box<dyn Error>> {
    let context = context(Instant::now() + Duration::from_secs(1))?;
    assert!(matches!(
        CollectionOutcome::from_data(&context, vec![data(8)]),
        Err(DriverError::ValidationError(_))
    ));
    assert!(matches!(
        CollectionOutcome::from_data(&context, vec![data(7), data(7)]),
        Err(DriverError::ValidationError(_))
    ));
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
            std::thread::sleep(Duration::from_millis(20));
            Ok(())
        })
        .await;
    assert!(matches!(result, Err(DriverError::Timeout(_))));
    Ok(())
}
