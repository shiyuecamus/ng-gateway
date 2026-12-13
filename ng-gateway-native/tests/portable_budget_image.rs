//! Observe the real host budget from an independently linked native image.

use libloading::{Library, Symbol};
use ng_gateway_native::budget::HostBudgetProvider;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::ffi::abi::{
    NgBudgetUsage, NgHostBudget, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_RETIRED,
};
use std::{env, error::Error, ffi::c_void, path::PathBuf, ptr};

struct Observation<'a> {
    original: &'a ByteBudget,
    used: Option<usize>,
}

type Observe = unsafe extern "C" fn(*mut c_void, NgBudgetUsage) -> u32;
type Exercise = unsafe extern "C" fn(NgHostBudget, Option<Observe>, *mut c_void) -> u32;

unsafe extern "C" fn observe(context: *mut c_void, usage: NgBudgetUsage) -> u32 {
    // SAFETY: The invoking test lends this exact context through the synchronous call.
    let Some(state) = (unsafe { context.cast::<Observation<'_>>().as_mut() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let used = state.original.used_bytes();
    if state.used.is_some()
        || usage.used != used as u64
        || usage.limit != state.original.limit() as u64
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    state.used = Some(used);
    NG_STATUS_OK
}

#[test]
#[ignore = "requires the separately compiled standard-registry budget image"]
fn separately_linked_budget_keeps_original_charge_and_refuses_closed_admission(
) -> Result<(), Box<dyn Error>> {
    let image = PathBuf::from(
        env::var_os("NG_TEST_PORTABLE_BUDGET_IMAGE").ok_or("missing built budget image")?,
    )
    .canonicalize()?;
    // SAFETY: The path points to the isolated product test image built from the SDK storage source.
    let library = unsafe { Library::new(image) }?;
    // SAFETY: The pinned budget fixture exports this exact C signature and the library remains retained.
    let exercise: Symbol<Exercise> = unsafe { library.get(b"ng_observe_sdk_storage\0") }?;
    let original = ByteBudget::try_new(32 * 1024)?;
    let provider = HostBudgetProvider::new(&original)?;
    let baseline = original.used_bytes();
    let mut state = Observation {
        original: &original,
        used: None,
    };
    let context = ptr::from_mut(&mut state).cast();
    // SAFETY: The verified fixture and the current host own both callbacks through the call.
    let result = unsafe { exercise(provider.callbacks(), Some(observe), context) };
    assert_eq!(result, NG_STATUS_OK);
    assert!(state.used.is_some_and(|used| used > baseline + 1024));
    assert_eq!(original.used_bytes(), baseline);
    assert!(provider.drained());
    state.used = None;
    provider.close();
    // SAFETY: The provider stays in scope during the second request and must refuse retention.
    let result = unsafe { exercise(provider.callbacks(), Some(observe), context) };
    assert_eq!(result, NG_STATUS_RESOURCE_RETIRED);
    assert!(state.used.is_none());
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
