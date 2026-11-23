//! Exact validated peer revisions, independent of a mutable monotonic-clock origin.

use opcua_types::{EncodingResult, Error, StatusCode};
use std::time::{Duration, Instant};

/// Three related peer fields become one valid immutable revision before cache mutation.
#[derive(Clone, Copy)]
pub(crate) struct SubscriptionRevision {
    pub(crate) publishing_interval: Duration,
    pub(crate) lifetime_count: u32,
    pub(crate) max_keep_alive_count: u32,
    pub(crate) keepalive_interval: Duration,
    pub(crate) lifetime_interval: Duration,
}

impl SubscriptionRevision {
    /// Check the actual monotonic origin before any Create, Modify or recovery publication.
    pub(crate) fn ensure_schedulable(&self, origin: Instant) -> EncodingResult<()> {
        if origin.checked_add(self.publishing_interval).is_none()
            || origin.checked_add(self.keepalive_interval).is_none()
            || origin.checked_add(self.lifetime_interval).is_none()
        {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Revised subscription exceeds monotonic scheduling range",
            ));
        }
        Ok(())
    }
}

impl TryFrom<(f64, u32, u32)> for SubscriptionRevision {
    type Error = Error;

    fn try_from(
        (publishing_ms, lifetime_count, max_keep_alive_count): (f64, u32, u32),
    ) -> EncodingResult<Self> {
        let invalid = || {
            Error::new(
                StatusCode::BadUnexpectedError,
                "Peer returned invalid revised subscription timing",
            )
        };
        if !publishing_ms.is_finite()
            || publishing_ms <= 0.0
            || max_keep_alive_count == 0
            || lifetime_count == 0
            || u64::from(lifetime_count) < u64::from(max_keep_alive_count) * 3
        {
            return Err(invalid());
        }
        let publishing_interval =
            Duration::try_from_secs_f64(publishing_ms / 1000.0).map_err(|_| invalid())?;
        if publishing_interval.is_zero() {
            return Err(invalid());
        }
        let keepalive_interval = publishing_interval
            .checked_mul(max_keep_alive_count)
            .ok_or_else(invalid)?;
        let lifetime_interval = publishing_interval
            .checked_mul(lifetime_count)
            .ok_or_else(invalid)?;
        Ok(Self {
            publishing_interval,
            lifetime_count,
            max_keep_alive_count,
            keepalive_interval,
            lifetime_interval,
        })
    }
}
