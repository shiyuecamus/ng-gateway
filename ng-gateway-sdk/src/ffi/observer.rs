//! Keep native observation local while the installed host owns the side effects.

use super::{
    abi::{
        NgByteSlice, NgHostObserver, NG_OBSERVER_BACKOFF, NG_OBSERVER_FAILURE, NG_OBSERVER_STATE,
        NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_RETIRED,
    },
    operation::Retained,
    wire,
};
use crate::{
    admission::ByteBudget,
    supervision::{
        observer::{NorthwardObserverLabels, Observer, ObserverFactory, SouthwardObserverLabels},
        state::{ConnectionState, FailureReport, RetryBudgetSnapshot},
    },
};

use serde::{Deserialize, Serialize};
use std::{ffi::c_void, sync::Arc, time::Duration};

type Report = unsafe extern "C" fn(*mut c_void, u32, NgByteSlice) -> u32;

/// A backoff report carries the original duration with nanosecond precision.
#[derive(Serialize, Deserialize)]
pub struct BackoffReport<Budget = RetryBudgetSnapshot> {
    pub delay: Duration,
    pub budget: Budget,
}

/// Local SDK observer retained from one installed host component.
pub struct NativeObserver {
    owner: Retained,
    original: ByteBudget,
    report: Report,
}

impl NativeObserver {
    /// Retain the installed observer before allowing the native loop to run.
    ///
    /// # Safety
    /// The observer comes from the original host and stays callable on native workers.
    pub unsafe fn from_abi(raw: NgHostObserver, original: &ByteBudget) -> Result<Self, u32> {
        let report = raw.report.ok_or(NG_STATUS_INVALID_BUFFER)?;
        // SAFETY: The host retains the published original context through this call.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            owner,
            original: original.clone(),
            report,
        })
    }

    fn deliver(&self, kind: u32, event: &impl Serialize) {
        let body = match wire::json(&self.original, event) {
            Ok(body) => body,
            Err(error) => {
                tracing::warn!(kind, %error, "native supervision report encoding failed");
                return;
            }
        };
        let bytes = NgByteSlice {
            data: body.as_ptr(),
            len: body.len() as u64,
        };
        // SAFETY: The retained provider and immutable data stay live through this borrow.
        let status = unsafe { (self.report)(self.owner.context(), kind, bytes) };
        if !matches!(status, NG_STATUS_OK | NG_STATUS_RESOURCE_RETIRED) {
            tracing::warn!(kind, status, "host supervision observer refused report");
        }
    }
}

impl Observer for NativeObserver {
    fn on_state(&self, state: &ConnectionState) {
        self.deliver(NG_OBSERVER_STATE, state);
    }

    fn on_failure(&self, report: &FailureReport) {
        self.deliver(NG_OBSERVER_FAILURE, report);
    }

    fn on_backoff(&self, delay: Duration, budget: &RetryBudgetSnapshot) {
        self.deliver(NG_OBSERVER_BACKOFF, &BackoffReport { delay, budget });
    }
}

pub(super) struct NativeObserverFactory(Arc<NativeObserver>);

impl From<NativeObserver> for NativeObserverFactory {
    fn from(observer: NativeObserver) -> Self {
        Self(Arc::new(observer))
    }
}

impl ObserverFactory for NativeObserverFactory {
    fn create_northward(&self, _: NorthwardObserverLabels) -> Arc<dyn Observer> {
        Arc::<NativeObserver>::clone(&self.0)
    }

    fn create_southward(&self, _: SouthwardObserverLabels) -> Arc<dyn Observer> {
        Arc::<NativeObserver>::clone(&self.0)
    }
}
