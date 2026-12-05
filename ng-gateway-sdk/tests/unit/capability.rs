use super::*;
use crate::{capability::tests, southward::opcua_client};
use ng_gateway_error::capability::CapabilityError;
use serde::Serializer;
use serde_json::Value;
use std::{
    future,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

struct Reservation {
    permit: OwnedSemaphorePermit,
    budget: ByteBudget,
}
impl ResponseReservation for Reservation {
    fn reserve_response(&self, bytes: usize) -> Result<ByteLease, CapabilityError> {
        self.budget
            .reserve(bytes)
            .ok_or(CapabilityError::ResourceExhausted {
                resource: "fixture response backing",
            })
    }
    fn allocation_budget(&self) -> &ByteBudget {
        &self.budget
    }
    fn response_limit(&self) -> usize {
        self.permit.num_permits()
    }
}
fn context(bytes: usize) -> (Context, Arc<Semaphore>) {
    let quota = Arc::new(Semaphore::new(bytes));
    let permit = Arc::clone(&quota)
        .try_acquire_many_owned(bytes as u32)
        .expect("fixture response admission");
    // The wire ceiling is independent of the original domain's authority metadata.
    let root41 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root41.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let authority =
        Authority::new(budget.clone()).expect("fixture original cancellation authority");
    (
        Context::new(
            Instant::now() + Duration::from_secs(1),
            authority,
            Arc::new(Reservation { permit, budget }),
        )
        .expect("fixture admitted operation scope"),
        quota,
    )
}
#[test]
fn response_clone_retains_admission_after_context_and_original_reply_leave(
) -> Result<(), CapabilityError> {
    let (context, quota) = context(128);
    let response = context.respond(&serde_json::json!({"value":"observed"}))?;
    let bytes = Bytes::from(response);
    let retained = bytes.clone();
    drop(context);
    drop(bytes);
    assert_eq!(quota.available_permits(), 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&retained)
            .map_err(|cause| CapabilityError::ExecutionError(cause.to_string()))?["value"],
        "observed"
    );
    drop(retained);
    assert_eq!(quota.available_permits(), 128);
    Ok(())
}
#[test]
fn encoded_boundary_and_nonrepeatable_serialization_cannot_grow_an_unadmitted_buffer() {
    let (context, quota) = context(4);
    assert!(matches!(
        context.respond(&"too large"),
        Err(CapabilityError::ResourceExhausted { .. })
    ));
    struct Changes(AtomicUsize);
    impl Serialize for Changes {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_str(if self.0.fetch_add(1, Ordering::AcqRel) == 0 {
                ""
            } else {
                "changed"
            })
        }
    }
    assert!(matches!(
        context.respond(&Changes(AtomicUsize::new(0))),
        Err(CapabilityError::ExecutionError(_))
    ));
    drop(context);
    assert_eq!(quota.available_permits(), 4);
}
#[test]
fn host_refuses_foreign_reply_origin_and_retains_the_original_admitted_backing(
) -> Result<(), CapabilityError> {
    let (context, quota) = context(128);
    let reply = context.retain(context.respond(&())?)?;
    let (foreign, foreign_quota) = tests::context(128);
    assert!(matches!(
        context.retain(foreign.respond(&())?),
        Err(CapabilityError::ConfigurationError(_))
    ));
    drop(foreign);
    assert_eq!(foreign_quota.available_permits(), 128);
    assert!(matches!(
        context.retain(Reply {
            body: Bytes::from_static(b"invalid"),
            reservation: context.reservation.clone(),
        }),
        Err(CapabilityError::ExecutionError(_))
    ));
    drop(context);
    assert_eq!(quota.available_permits(), 0);
    drop(reply);
    assert_eq!(quota.available_permits(), 128);
    Ok(())
}
#[tokio::test]
async fn deadline_and_revocation_stop_pending_observation_without_renewing_authority() {
    let (mut context, _) = context(128);
    context.deadline = Instant::now() + Duration::from_millis(10);
    assert!(matches!(
        context
            .observe(future::pending::<Result<(), CapabilityError>>())
            .await,
        Err(CapabilityError::Timeout(_))
    ));
    let (context, _) = tests::context(128);
    context.cancellation().cancel();
    assert!(matches!(
        context.respond(&0),
        Err(CapabilityError::ServiceUnavailable)
    ));
    assert!(matches!(
        context
            .observe(async { Ok::<(), CapabilityError>(()) })
            .await,
        Err(CapabilityError::ServiceUnavailable)
    ));
}
#[test]
fn registry_rejects_repeated_platforms_and_invalid_wire_schemas() {
    let mut definition = opcua_client::PUBLIC_CERTIFICATE_CAPABILITIES[0];
    definition.platforms = &[BinaryOsType::Linux, BinaryOsType::Linux];
    assert!(definition.validate().is_err());
    definition.platforms = &[BinaryOsType::Linux];
    definition.response_schema = "[]";
    assert!(definition.validate().is_err());
}

/// Native scratch and response encoding compete in the same original host domain.
#[test]
fn original_native_work_refuses_response_allocation_and_recovers_after_actual_release(
) -> Result<(), CapabilityError> {
    let (context, quota) = context(128);
    let budget = context.allocation_budget().clone();
    let scratch = budget.reserve(budget.limit() - budget.used_bytes()).ok_or(
        CapabilityError::ResourceExhausted {
            resource: "fixture native scratch",
        },
    )?;
    let calls = AtomicUsize::new(0);
    struct CountSerialization<'a>(&'a AtomicUsize);
    impl Serialize for CountSerialization<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.0.fetch_add(1, Ordering::AcqRel);
            serializer.serialize_unit()
        }
    }
    assert!(matches!(
        context.respond(&CountSerialization(&calls)),
        Err(CapabilityError::ResourceExhausted { .. })
    ));
    assert_eq!(
        calls.load(Ordering::Acquire),
        1,
        "refuse before allocating or serializing output"
    );
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(scratch);
    let response = context.respond(&())?;
    let bytes = Bytes::from(response);
    let alias = bytes.clone();
    drop(bytes);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        4 + ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(quota.available_permits(), 0);
    drop(alias);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(quota.available_permits(), 128);
    Ok(())
}

/// A synchronous poll that crosses the absolute deadline cannot publish a late success.
#[tokio::test]
async fn completed_poll_rechecks_the_original_absolute_deadline() {
    let (mut context, _) = context(128);
    context.deadline = Instant::now() + Duration::from_millis(5);
    let result = context
        .observe(async {
            thread::sleep(Duration::from_millis(15));
            Ok::<(), CapabilityError>(())
        })
        .await;
    assert!(matches!(result, Err(CapabilityError::Timeout(_))));
}

/// An observed native failure keeps its original cause even if that poll crosses the deadline.
#[tokio::test]
async fn completed_failed_poll_preserves_the_original_native_cause() {
    let (mut context, _) = context(128);
    context.deadline = Instant::now() + Duration::from_millis(5);
    let result = context
        .observe(async {
            thread::sleep(Duration::from_millis(15));
            Err::<(), CapabilityError>(CapabilityError::ExecutionError(
                "original native refusal".into(),
            ))
        })
        .await;
    assert!(
        matches!(result, Err(CapabilityError::ExecutionError(reason)) if reason == "original native refusal")
    );
}

/// Refused operation storage cannot consume the original operation slot or root receipt.
#[test]
fn context_constructor_refuses_original_domain_and_returns_all_unpublished_owners(
) -> Result<(), CapabilityError> {
    let root42 = ByteBudget::control_bytes().expect("test root layout");
    let root_budget = ByteBudget::try_new(root42.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let root43 = ByteBudget::control_bytes().expect("test root layout");
    let denied = ByteBudget::try_new(root43.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let quota = Arc::new(Semaphore::new(1));
    let reservation = Arc::new(Reservation {
        permit: Arc::clone(&quota)
            .try_acquire_owned()
            .map_err(|_| exhausted("fixture permit"))?,
        budget: denied.clone(),
    });
    let result = Context::new(
        Instant::now() + Duration::from_secs(1),
        Authority::new(root_budget.clone()).map_err(cancellation_error)?,
        reservation,
    );
    assert!(matches!(
        result,
        Err(CapabilityError::ResourceExhausted {
            resource: "capability cancellation storage"
        })
    ));
    assert_eq!(
        denied.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(
        root_budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(quota.available_permits(), 1);
    Ok(())
}

/// Native derivation is admitted, never renews a deadline, and cancellation remains local.
#[test]
fn native_child_refusal_recovers_without_changing_parent_or_absolute_lifetime(
) -> Result<(), CapabilityError> {
    let (context, _) = context(128);
    let budget = context.allocation_budget().clone();
    let baseline = budget.used_bytes();
    let occupied = budget
        .reserve(budget.limit() - baseline)
        .ok_or_else(|| exhausted("fixture occupancy"))?;
    assert!(matches!(
        context.child(),
        Err(CapabilityError::ResourceExhausted { .. })
    ));
    assert!(context.check().is_ok());
    drop(occupied);
    let child = context.child()?;
    assert_eq!(child.deadline(), context.deadline());
    assert!(matches!(
        child.child(),
        Err(CapabilityError::ConfigurationError(_))
    ));
    child.cancellation().cancel();
    assert!(context.check().is_ok());
    assert!(matches!(
        child.check(),
        Err(CapabilityError::ServiceUnavailable)
    ));
    drop(child);
    assert_eq!(budget.used_bytes(), baseline);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
