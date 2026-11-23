//! Original-domain publication demand and exact trigger identity without detached watch allocations.

use crate::services::subscriptions::PublishLimits;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::sync::Mutex;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    EncodingResult,
};
use std::{
    num::NonZeroUsize,
    time::{Duration, Instant},
};
use tokio::sync::Notify;

/// Consistent immutable limits and the original caller's monotonic trigger instant.
#[derive(Clone, Copy, Debug)]
pub struct PublicationSnapshot {
    /// Bounded pipeline metadata, copied without allocating payload or synchronization backing.
    pub limits: PublishLimits,
    /// Exact supplied trigger identity; the consumer retains the existing strictly-newer rule.
    pub trigger: Instant,
}

/// One admitted semantic owner replaces limit and trigger watch heaps.
/// It has no Session back-reference or application callback under its metadata mutex.
pub struct PublicationDemand {
    state: Mutex<PublicationSnapshot>,
    changed: Notify,
}
impl PublicationDemand {
    /// Create the scalar publication observer in the original budget domain.
    pub fn new(budget: &ByteBudget, maximum: NonZeroUsize) -> EncodingResult<SharedDecoded<Self>> {
        SharedDecoded::build(DecodeScope::new(budget), |_| {
            Ok(Self {
                state: Mutex::new(PublicationSnapshot {
                    limits: PublishLimits::new(maximum),
                    trigger: Instant::now(),
                }),
                changed: Notify::new(),
            })
        })
    }

    /// Observe consistent scalar demand without a raw lock or sender/receiver allocation escape.
    pub fn snapshot(&self) -> PublicationSnapshot {
        *self.state.lock()
    }

    /// Recalculate the existing bounded pipeline from actual measured roundtrip latency.
    pub fn record_roundtrip(&self, elapsed: Duration) {
        self.state.lock().limits.update_message_roundtrip(elapsed);
        self.changed.notify_waiters();
    }

    /// Recalculate demand from the actual resident subscription count and typed interval.
    pub fn subscriptions_changed(&self, count: usize, interval: Duration) {
        self.state
            .lock()
            .limits
            .update_subscriptions(count, interval);
        self.changed.notify_waiters();
    }

    /// Preserve the exact original trigger instant; wake only after releasing metadata ownership.
    pub fn request_publish(&self, at: Instant) {
        self.state.lock().trigger = at;
        self.changed.notify_waiters();
    }

    /// Register before reading the trigger so publication between observation and await cannot be lost.
    pub async fn trigger_after(&self, seen: Instant) -> Instant {
        loop {
            let changed = self.changed.notified();
            let trigger = self.snapshot().trigger;
            if trigger > seen {
                return trigger;
            }
            changed.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    /// Full original quota permits scalar demand updates and wakes the already registered real observer.
    #[tokio::test]
    async fn publication_original_trigger_wakes_at_full_quota_and_last_observer_retains_backing(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let demand = PublicationDemand::new(&budget, NonZeroUsize::MIN)?;
        let original = demand.snapshot().trigger;
        let observer = demand.clone();
        let retained = budget.used_bytes();
        let pressure = budget
            .reserve(budget.limit() - retained)
            .ok_or(opcua_types::StatusCode::BadInternalError)?;
        {
            let changed = observer.trigger_after(original);
            tokio::pin!(changed);
            assert!(changed.as_mut().now_or_never().is_none());
            let at = original + Duration::from_nanos(1);
            demand.subscriptions_changed(1, Duration::from_micros(125));
            demand.record_roundtrip(Duration::from_millis(20));
            demand.request_publish(at);
            assert_eq!(changed.await, at);
            assert_eq!(budget.used_bytes(), budget.limit());
        }
        drop(demand);
        drop(pressure);
        assert_eq!(budget.used_bytes(), retained);
        drop(observer);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
