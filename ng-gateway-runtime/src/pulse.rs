//! Coalesced challenges answered inside an owner's actual work loop.

use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::atomic::{AtomicU64, Ordering},
};
use tokio::{
    sync::Notify,
    time::{timeout_at, Instant},
};

/// A watchdog or probe can issue a challenge. Only the supervised loop can acknowledge it.
#[derive(Default)]
pub struct OwnerPulse {
    requested: AtomicU64,
    observed: AtomicU64,
    wake: Notify,
    changed: Notify,
}

impl OwnerPulse {
    /// Wait for evidence produced after this probe started, under the caller's absolute deadline.
    pub async fn check(&self, until: Instant) -> StdResult<()> {
        let before = self
            .requested
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                value.checked_add(1)
            })
            .map_err(|_| IoError::other("owner pulse sequence exhausted"))?;
        let expected = before + 1;
        self.wake.notify_one();
        timeout_at(until, async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.observed.load(Ordering::Acquire) >= expected {
                    break;
                }
                changed.await;
            }
        })
        .await
        .map_err(|_| StdErrorKind::TimedOut.into())
    }

    /// Retrieve the newest coalesced challenge from the loop that services actual work.
    pub async fn requested(&self) -> u64 {
        self.wake.notified().await;
        self.requested.load(Ordering::Acquire)
    }

    /// Acknowledge the challenge after any dependent owners required for this response.
    pub fn confirm(&self, generation: u64) {
        self.observed.fetch_max(generation, Ordering::Release);
        self.changed.notify_waiters();
    }
}
