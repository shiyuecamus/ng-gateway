//! Count actual entries into this actor's instrumented tasks, including
//! spurious wakeups. Other actors and runtime tasks cannot contribute.

use super::AppActor;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tracing::{
    span::{Attributes, Id, Record},
    subscriber::with_default,
    Event, Metadata, Subscriber,
};

#[derive(Clone, Default)]
pub(super) struct TaskActivity(Arc<AtomicUsize>);

impl TaskActivity {
    pub(super) fn observe(actor: &mut AppActor) -> Self {
        let counter = Self::default();
        actor.span = with_default(counter.clone(), || tracing::info_span!("delivery-polls"));
        assert!(!actor.span.is_disabled());
        counter
    }

    pub(super) fn polls(&self) -> usize {
        let count = self.0.load(Ordering::Acquire);
        assert!(count > 0, "no worker activity was observed");
        count
    }
}

impl Subscriber for TaskActivity {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_span() && metadata.name() == "delivery-polls"
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn enter(&self, id: &Id) {
        assert_eq!(id.into_u64(), 1);
        self.0.fetch_add(1, Ordering::Release);
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, _: &Event<'_>) {}
    fn exit(&self, _: &Id) {}
}
