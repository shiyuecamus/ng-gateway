use ng_gateway_sdk::{
    admission::ByteBudget,
    allocation::Shared,
    ffi::{
        abi::{
            NgBudgetUsage, NgHostBudget, NG_STATUS_INVALID_BUFFER, NG_STATUS_RESOURCE_LIMIT,
            NG_STATUS_RESOURCE_RETIRED,
        },
        budget::{BudgetError, HostBudget},
    },
};
use std::{ffi::c_void, hint::black_box};

type Observe = unsafe extern "C" fn(*mut c_void, NgBudgetUsage) -> u32;

/// Retain actual SDK backing in the caller's budget and allow synchronous observation.
///
/// # Safety
/// The host keeps both ABI contexts live through the callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ng_observe_sdk_storage(
    raw: NgHostBudget,
    observe: Option<Observe>,
    context: *mut c_void,
) -> u32 {
    let Some(observe) = observe else {
        return NG_STATUS_INVALID_BUFFER;
    };
    // SAFETY: This ABI entry borrows a live host budget before retaining it.
    let host = match unsafe { HostBudget::from_abi(raw) } {
        Ok(host) => host,
        Err(BudgetError::Retired) => return NG_STATUS_RESOURCE_RETIRED,
        Err(BudgetError::Capacity) => return NG_STATUS_RESOURCE_LIMIT,
        Err(_) => return NG_STATUS_INVALID_BUFFER,
    };
    let Ok(original) = ByteBudget::from_host(host) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    let Ok(payload) = Shared::try_new(&original, || [37_u8; 2048]) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    // SAFETY: The original host keeps its observation context live through this call.
    let verdict = unsafe {
        observe(
            context,
            NgBudgetUsage {
                used: original.used_bytes() as u64,
                limit: original.limit() as u64,
            },
        )
    };
    black_box(&*payload);
    verdict
}
