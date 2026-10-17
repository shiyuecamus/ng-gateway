use super::*;
use serde::Serializer;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

struct Reservation {
    permit: OwnedSemaphorePermit,
}
impl ResponseReservation for Reservation {
    fn response_limit(&self) -> usize {
        self.permit.num_permits()
    }
}
fn context(bytes: usize) -> (Context, Arc<Semaphore>) {
    let quota = Arc::new(Semaphore::new(bytes));
    let permit = Arc::clone(&quota)
        .try_acquire_many_owned(bytes as u32)
        .expect("fixture response admission");
    (
        Context::new(
            Instant::now() + Duration::from_secs(1),
            CancellationToken::new(),
            Arc::new(Reservation { permit }),
        ),
        quota,
    )
}
#[test]
fn response_clone_retains_admission_after_context_and_original_reply_leave() -> DriverResult<()> {
    let (context, quota) = context(128);
    let response = context.respond(&serde_json::json!({"value":"observed"}))?;
    let retained = response.body.clone();
    drop(context);
    drop(response);
    assert_eq!(quota.available_permits(), 0);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&retained)
            .map_err(|cause| DriverError::ExecutionError(cause.to_string()))?["value"],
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
        Err(DriverError::ResourceExhausted { .. })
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
        Err(DriverError::ExecutionError(_))
    ));
    drop(context);
    assert_eq!(quota.available_permits(), 4);
}
#[test]
fn host_retains_a_native_reply_even_when_the_driver_did_not_attach_admission() -> DriverResult<()> {
    let (context, quota) = context(128);
    let reply = context.retain(Reply {
        body: Bytes::from_static(b"null"),
    })?;
    assert!(matches!(
        context.retain(Reply {
            body: Bytes::from_static(b"invalid")
        }),
        Err(DriverError::ExecutionError(_))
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
            .observe(std::future::pending::<DriverResult<()>>())
            .await,
        Err(DriverError::Timeout(_))
    ));
    let (context, _) = super::tests::context(128);
    context.cancellation().cancel();
    assert!(matches!(
        context.respond(&0),
        Err(DriverError::ServiceUnavailable)
    ));
    assert!(matches!(
        context.observe(async { Ok(()) }).await,
        Err(DriverError::ServiceUnavailable)
    ));
}
#[test]
fn registry_rejects_repeated_platforms_and_invalid_wire_schemas() {
    let mut definition = crate::southward::opcua_client::PUBLIC_CERTIFICATE_CAPABILITIES[0];
    definition.platforms = &[BinaryOsType::Linux, BinaryOsType::Linux];
    assert!(definition.validate().is_err());
    definition.platforms = &[BinaryOsType::Linux];
    definition.response_schema = "[]";
    assert!(definition.validate().is_err());
}
