//! A late log callback must leave later image producers undispatched.

use super::{poll_callbacks, Callback, CallbackBatch};
use ng_gateway_domain::domain::native_artifact::{NativeImageError, PluginKind};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_sdk::ffi::abi::{NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE};
use std::{cell::Cell, error::Error, mem::size_of, sync::Arc, thread, time::Duration};
use tokio::{sync::Semaphore, time::Instant};

thread_local! {
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
    static FIRST_RETURNED: Cell<bool> = const { Cell::new(false) };
    static SECOND_STARTED: Cell<bool> = const { Cell::new(false) };
}

extern "C" fn late() -> u32 {
    let Some(deadline) = DEADLINE.get() else {
        return NG_STATUS_PLUGIN_FAILURE;
    };
    thread::sleep(deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(1));
    FIRST_RETURNED.set(true);
    NG_STATUS_OK
}

extern "C" fn next() -> u32 {
    SECOND_STARTED.set(true);
    NG_STATUS_OK
}

#[test]
fn late_poll_fences_peers() -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(16 * 1024)?;
    let used = budget.used_bytes();
    let mut backing = ByteLease::new(budget.clone());
    assert!(backing.grow(2 * size_of::<Callback>()));
    let slots = Arc::new(Semaphore::new(1));
    let slot = Arc::clone(&slots).try_acquire_owned()?;
    let callbacks = vec![
        Callback {
            kind: PluginKind::Southward,
            id: 1,
            poll: late,
        },
        Callback {
            kind: PluginKind::Northward,
            id: 2,
            poll: next,
        },
    ];
    let batch = CallbackBatch {
        callbacks,
        backing,
        slot: Some(slot),
    };
    let deadline = Instant::now() + Duration::from_millis(100);
    DEADLINE.set(Some(deadline));
    assert!(matches!(
        poll_callbacks(batch, deadline),
        Err(NativeImageError::Owner(_))
    ));
    assert!(FIRST_RETURNED.get());
    assert!(
        !SECOND_STARTED.get(),
        "started another image after the first callback crossed the deadline"
    );
    assert_eq!(slots.available_permits(), 1);
    assert_eq!(budget.used_bytes(), used);
    Ok(())
}
