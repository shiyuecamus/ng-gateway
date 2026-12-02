//! One resizable admission owner shared by active and newly queued collections.

use ng_gateway_domain::error::{NGError, NGResult};
use ng_gateway_sdk::error::{DriverError, DriverResult};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

struct State {
    limit: usize,
    active: usize,
}

pub(super) struct CollectionConcurrency {
    state: Mutex<State>,
    changed: Notify,
}

impl CollectionConcurrency {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            state: Mutex::new(State {
                limit: limit.max(1),
                active: 0,
            }),
            changed: Notify::new(),
        }
    }

    pub(super) fn set_limit(&self, limit: usize) -> NGResult<()> {
        self.state
            .lock()
            .map_err(|_| {
                NGError::InvalidStateError("collection admission owner unavailable".into())
            })?
            .limit = limit.max(1);
        self.changed.notify_waiters();
        Ok(())
    }

    pub(super) fn snapshot(&self) -> NGResult<(usize, usize)> {
        let state = self.state.lock().map_err(|_| {
            NGError::InvalidStateError("collection admission owner unavailable".into())
        })?;
        Ok((state.active, state.limit))
    }

    pub(super) async fn acquire(self: &Arc<Self>) -> DriverResult<CollectionPermit> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| DriverError::ServiceUnavailable)?;
                if state.active < state.limit {
                    state.active += 1;
                    return Ok(CollectionPermit {
                        owner: Arc::clone(self),
                    });
                }
            }
            notified.await;
        }
    }
}

pub(super) struct CollectionPermit {
    owner: Arc<CollectionConcurrency>,
}
impl Drop for CollectionPermit {
    fn drop(&mut self) {
        match self.owner.state.lock() {
            Ok(mut state) => {
                state.active -= 1;
            }
            Err(error) => {
                tracing::error!(%error, "collection admission owner is poisoned; admission remains closed");
            }
        }
        self.owner.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn lowering_the_limit_keeps_all_live_permits_in_the_same_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = Arc::new(CollectionConcurrency::new(2));
        let first = budget.acquire().await?;
        let second = budget.acquire().await?;
        budget.set_limit(1)?;
        assert!(
            tokio::time::timeout(Duration::from_millis(1), budget.acquire())
                .await
                .is_err()
        );
        drop(first);
        assert!(
            tokio::time::timeout(Duration::from_millis(1), budget.acquire())
                .await
                .is_err()
        );
        assert_eq!(budget.snapshot()?, (1, 1));
        drop(second);
        let third = budget.acquire().await?;
        assert_eq!(budget.snapshot()?, (1, 1));
        drop(third);
        assert_eq!(budget.snapshot()?, (0, 1));
        Ok(())
    }
}
