//! The host owns connection snapshots, metrics, and reconnect effects.

use crate::endpoint::Endpoint;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    ffi::{
        abi::{
            NgByteSlice, NgHostObserver, NG_OBSERVER_BACKOFF, NG_OBSERVER_FAILURE,
            NG_OBSERVER_STATE, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
            NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
        },
        observer::BackoffReport,
    },
    supervision::observer::Observer,
};
use serde_json::Error as JsonError;
use std::{
    ffi::c_void,
    io::Result as StdResult,
    panic::{catch_unwind, AssertUnwindSafe},
    slice,
    sync::Arc,
};

struct Installed {
    original: ByteBudget,
    owner: Arc<dyn Observer>,
}

/// One observer bound by the original component before publishing its report callback.
pub struct ObserverProvider {
    endpoint: Endpoint<Installed>,
}

impl ObserverProvider {
    /// Retain the actual app or channel callback without changing its scope.
    pub fn new(original: &ByteBudget, owner: Arc<dyn Observer>) -> StdResult<Self> {
        let endpoint = Endpoint::new(original, || Installed {
            original: original.clone(),
            owner,
        })?;
        Ok(Self { endpoint })
    }

    /// Offer the installed context for retention by the already configured component.
    pub fn callbacks(&self) -> NgHostObserver {
        NgHostObserver {
            owner: self.endpoint.callbacks(),
            report: Some(report),
        }
    }

    /// Reject subsequent reports when this original observer retires.
    pub fn close(&self) {
        self.endpoint.close();
    }
}

unsafe extern "C" fn report(context: *mut c_void, kind: u32, bytes: NgByteSlice) -> u32 {
    // SAFETY: The caller retains this exact installed context during the synchronous borrow.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    let Ok(length) = usize::try_from(bytes.len) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    if bytes.data.is_null() || length == 0 || length > isize::MAX as usize {
        return NG_STATUS_INVALID_BUFFER;
    }
    if !matches!(
        kind,
        NG_OBSERVER_STATE | NG_OBSERVER_FAILURE | NG_OBSERVER_BACKOFF
    ) {
        return NG_STATUS_INVALID_BUFFER;
    }
    let Some(credit) = installed.original.reserve(length) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    // SAFETY: The caller retains this immutable data for the whole report call.
    let data = unsafe { slice::from_raw_parts(bytes.data, length) };
    let parsed = catch_unwind(AssertUnwindSafe(|| match kind {
        NG_OBSERVER_STATE => {
            let state = serde_json::from_slice(data)?;
            installed.owner.on_state(&state);
            Ok(())
        }
        NG_OBSERVER_FAILURE => {
            let failure = serde_json::from_slice(data)?;
            installed.owner.on_failure(&failure);
            Ok(())
        }
        NG_OBSERVER_BACKOFF => {
            let BackoffReport { delay, budget } = serde_json::from_slice(data)?;
            installed.owner.on_backoff(delay, &budget);
            Ok::<_, JsonError>(())
        }
        _ => unreachable!("validated supervision report kind"),
    }));
    drop(credit);
    match parsed {
        Ok(Ok(())) => NG_STATUS_OK,
        Ok(Err(_)) => NG_STATUS_INVALID_BUFFER,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}
