//! Original-domain shared application callbacks retain admitted storage through their final observer.

use crate::{MonitoredItemMap, OnSubscriptionNotificationCore};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::sync::Mutex;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    EncodingResult, NotificationMessage,
};
#[cfg(test)]
use std::sync::Arc;

/// A subscription callback's actual shared block, boxed implementation and admitted capture backing.
/// Cloning retains the originating owners without copying captures or allocating replacement credit.
#[derive(Clone)]
pub struct SubscriptionCallback {
    inner: SharedDecoded<Mutex<Box<dyn OnSubscriptionNotificationCore>>>,
}

impl SubscriptionCallback {
    /// Admit the concrete callback backing before invoking the application factory.
    /// Dynamic capture backing must be created in this scope or retain its own original admitted owner.
    pub fn build<T: OnSubscriptionNotificationCore + 'static>(
        scope: DecodeScope,
        build: impl FnOnce(&DecodeScope) -> EncodingResult<T>,
    ) -> EncodingResult<Self> {
        let inner = SharedDecoded::build(scope, |scope| {
            scope.reserve_array::<T>(1)?;
            let callback = build(scope)?;
            Ok(Mutex::new(
                Box::new(callback) as Box<dyn OnSubscriptionNotificationCore>
            ))
        })?;
        Ok(Self { inner })
    }

    /// Borrow the exact originating domain for resident indexes owned by this callback's subscription.
    pub(crate) fn allocation_budget(&self) -> &ByteBudget {
        self.inner.allocation_budget()
    }

    /// Cache publication checks actual domain identity rather than substituting equivalent limits.
    pub(crate) fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            self.inner.allocation_budget(),
            budget,
        )
    }

    /// Immutable callback identity fences desired-model replacement without inspecting user captures.
    pub(crate) fn same_owner(&self, other: &Self) -> bool {
        SharedDecoded::ptr_eq(&self.inner, &other.inner)
    }

    /// One logical callback serializes mutable application dispatch while retaining every original guard.
    pub(crate) fn dispatch(&self, notification: &NotificationMessage, items: MonitoredItemMap<'_>) {
        self.inner
            .lock()
            .on_subscription_notification(notification, items);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct Capture {
        budget: ByteBudget,
        retired: Arc<AtomicBool>,
    }
    impl OnSubscriptionNotificationCore for Capture {
        fn on_subscription_notification(
            &mut self,
            _notification: &NotificationMessage,
            _items: MonitoredItemMap<'_>,
        ) {
        }
    }
    impl Drop for Capture {
        fn drop(&mut self) {
            assert!(
                self.budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"),
                "capture outlived its actual original backing credit"
            );
            self.retired.store(true, Ordering::Release);
        }
    }

    #[test]
    fn callback_full_original_pool_refuses_before_application_factory() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut pressure = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - budget.used_bytes()));
        let calls = AtomicUsize::new(0);
        let retired = Arc::new(AtomicBool::new(false));
        let result = SubscriptionCallback::build(DecodeScope::new(&budget), |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(Capture {
                budget: budget.clone(),
                retired: Arc::clone(&retired),
            })
        });
        assert!(
            matches!(result,Err(ref error)if error.status()==opcua_types::StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!retired.load(Ordering::Acquire));
        drop(pressure);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn callback_clones_at_full_quota_and_final_observer_retires_original_capture(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let retired = Arc::new(AtomicBool::new(false));
        let callback = SubscriptionCallback::build(DecodeScope::new(&budget), |_| {
            Ok(Capture {
                budget: budget.clone(),
                retired: Arc::clone(&retired),
            })
        })?;
        assert!(callback.is_admitted_by(&budget));
        assert!(!callback.is_admitted_by(&foreign));
        let retained = budget.used_bytes();
        assert!(retained > ByteBudget::control_bytes().expect("root layout"));
        let mut pressure = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - retained));
        let observer = callback.clone();
        drop(callback);
        assert!(!retired.load(Ordering::Acquire));
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(pressure);
        assert_eq!(budget.used_bytes(), retained);
        drop(observer);
        assert!(retired.load(Ordering::Acquire));
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
