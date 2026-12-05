//! The actual Core response reservation survives the last encoded body alias.

use super::{
    Authority, ByteBudget, CapabilityOwner, Context, CreditMutex, Reservation, Spinlock, Telemetry,
};
use bytes::Bytes;
use ng_gateway_error::capability::CapabilityError;
use ng_gateway_native::{
    budget::HostBudgetProvider, capability_response::CapabilityResponseProvider,
};
use ng_gateway_runtime::admission::task::TaskSet;
use ng_gateway_sdk::{admission::ByteBudget as SdkBudget, ffi::budget::HostBudget};
use std::{
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

/// Observe the retained authority charge before any calls enter the installed owner.
pub(crate) async fn retained_authority_bytes(
    owner: &CapabilityOwner,
) -> Result<usize, Box<dyn Error>> {
    let registry = owner.tasks.lock().await;
    assert!(registry.is_empty());
    let registry_bytes = TaskSet::<()>::storage_bytes(registry.capacity())?;
    let (_, used) = owner.admission_state();
    let bytes = used
        .checked_sub(registry_bytes)
        .ok_or("missing registry charge")?;
    assert!(bytes > 0);
    Ok(bytes)
}

pub(crate) async fn original_response(
    budget: &ByteBudget,
    count: &Arc<Semaphore>,
    request_bytes: usize,
    response_limit: usize,
    deadline: Instant,
) -> Result<Context, Box<dyn Error>> {
    let original = HostBudgetProvider::retained_sdk(budget)?;
    let admitted = original
        .reserve(request_bytes + response_limit)
        .ok_or("missing host admission")?;
    let reservation = Arc::new(Reservation {
        _count: Arc::clone(count).acquire_owned().await?,
        bytes: CreditMutex::new_with_raw_mutex(admitted, Spinlock::new()),
        budget: original.clone(),
        request_bytes,
        response_limit,
        telemetry: Arc::new(Telemetry::new()),
    });
    Ok(Context::new(
        deadline,
        Authority::new(original)?,
        reservation,
    )?)
}

#[tokio::test]
async fn native_response_retains_original_admission_through_last_body_alias(
) -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let baseline = budget.used_bytes();
    let count = Arc::new(Semaphore::new(1));
    let response_limit = 8192;
    let deadline = Instant::now() + Duration::from_secs(5);
    let host = original_response(&budget, &count, 7, response_limit, deadline).await?;
    let response = CapabilityResponseProvider::new(host)?;
    let general = HostBudgetProvider::new(&budget)?;
    // SAFETY: The fixture retains this actual installed host budget through the native retain.
    let native_budget =
        SdkBudget::from_host(unsafe { HostBudget::from_abi(general.callbacks()) }?)?;
    // SAFETY: The original Core response capability is live and retained during installation.
    let native = unsafe {
        Context::from_native_response(
            response.callbacks(),
            &native_budget,
            deadline,
            Authority::new(native_budget.clone())?,
        )
    }?;
    let before = budget.used_bytes();
    let payload = "v".repeat(4096);
    let reply = native.retain(native.respond(&payload)?)?;
    let length = reply.as_ref().len();
    assert_eq!(length, payload.len() + 2);
    let controls = budget
        .used_bytes()
        .checked_sub(before)
        .ok_or("original credit disappeared")?;
    assert!(controls > 0 && controls < length);
    assert!(matches!(
        native.respond(&"v".repeat(response_limit)),
        Err(CapabilityError::ResourceExhausted { .. })
    ));
    let body = Bytes::from(reply);
    let alias = body.clone();
    drop(body);
    response.close();
    assert!(matches!(
        native.respond(&"new"),
        Err(CapabilityError::ServiceUnavailable)
    ));
    drop(native);
    drop(native_budget);
    drop(response);
    drop(general);
    assert_eq!(count.available_permits(), 0);
    assert_eq!(alias.len(), length);
    assert_eq!(&alias[1..alias.len() - 1], payload.as_bytes());
    drop(alias);
    assert_eq!(count.available_permits(), 1);
    assert_eq!(budget.used_bytes(), baseline);
    println!("OBSERVED_NATIVE_CAPABILITY_RESPONSE\t{length}\t{controls}\tprepaid-response\tclosed-refused\tlast-alias-retired-original-count-and-bytes");
    Ok(())
}
