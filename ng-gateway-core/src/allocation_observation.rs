//! Optional operation attribution for an explicitly installed allocation observer.

use std::{
    future::{poll_fn, Future},
    pin::pin,
    sync::OnceLock,
};

type SwapLabel = fn(&'static str) -> &'static str;

pub(crate) static ALLOCATION_LABELS: OnceLock<SwapLabel> = OnceLock::new();

pub(crate) struct Attribution(Option<(SwapLabel, &'static str)>);

impl Attribution {
    pub(crate) fn enter(label: &'static str) -> Self {
        Self(ALLOCATION_LABELS.get().map(|swap| (*swap, swap(label))))
    }

    pub(crate) async fn during<T>(label: &'static str, work: impl Future<Output = T>) -> T {
        if ALLOCATION_LABELS.get().is_none() {
            return work.await;
        }
        let mut work = pin!(work);
        poll_fn(|context| {
            let _scope = Self::enter(label);
            work.as_mut().poll(context)
        })
        .await
    }
}

impl Drop for Attribution {
    fn drop(&mut self) {
        if let Some((swap, previous)) = self.0 {
            swap(previous);
        }
    }
}
