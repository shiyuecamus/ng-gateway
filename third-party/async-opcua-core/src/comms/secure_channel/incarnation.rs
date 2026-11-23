//! Local association identities are independent of reusable peer wire identifiers.

use opcua_types::StatusCode;
use std::{
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};

/// One small identifier is copied into actual owners, never separately heap-shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChannelIncarnation(NonZeroU64);

pub(super) struct IncarnationSequence(AtomicU64);

pub(super) static INCARNATIONS: IncarnationSequence = IncarnationSequence(AtomicU64::new(1));

impl IncarnationSequence {
    /// Uniqueness alone needs Relaxed ordering; OnceLock publishes each channel's chosen value.
    pub(super) fn issue(&self) -> Result<ChannelIncarnation, StatusCode> {
        let value = self
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1).filter(|_| next != 0)
            })
            .map_err(|_| StatusCode::BadResourceUnavailable)?;
        NonZeroU64::new(value)
            .map(ChannelIncarnation)
            .ok_or(StatusCode::BadResourceUnavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausted_local_incarnation_sequence_never_wraps_or_reuses_a_value() -> Result<(), StatusCode>
    {
        let sequence = IncarnationSequence(AtomicU64::new(u64::MAX - 1));
        assert_eq!(sequence.issue()?.0.get(), u64::MAX - 1);
        assert_eq!(sequence.issue(), Err(StatusCode::BadResourceUnavailable));
        assert_eq!(sequence.issue(), Err(StatusCode::BadResourceUnavailable));
        assert_eq!(sequence.0.load(Ordering::Relaxed), u64::MAX);
        Ok(())
    }
}
