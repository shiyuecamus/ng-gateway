//! Exact receiving text backing for actual diagnostic copies.

use super::{ByteBudget, ByteLease, DataLease};
use crate::allocation::BackingOwner;
use std::{
    fmt::{self, Arguments, Result as FmtResult, Write},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
};

/// Count UTF-8 formatting output without building an intermediate diagnostic.
struct Length(usize);

impl Write for Length {
    fn write_str(&mut self, value: &str) -> FmtResult {
        self.0 = self.0.checked_add(value.len()).ok_or(fmt::Error)?;
        Ok(())
    }
}

/// A second formatting pass cannot grow beyond its admitted backing.
struct ExactText {
    value: String,
    limit: usize,
}

impl Write for ExactText {
    fn write_str(&mut self, value: &str) -> FmtResult {
        if self
            .value
            .len()
            .checked_add(value.len())
            .is_none_or(|size| size > self.limit)
        {
            return Err(fmt::Error);
        }
        self.value.push_str(value);
        Ok(())
    }
}

impl ByteBudget {
    /// Build exact backing while its original lease remains a separate, earlier local.
    fn format_parts(&self, arguments: Arguments<'_>) -> StdResult<(String, ByteLease)> {
        let mut length = Length(0);
        fmt::write(&mut length, arguments).map_err(|_| StdErrorKind::InvalidData)?;
        let credit = self.reserve(length.0).ok_or(StdErrorKind::OutOfMemory)?;
        let mut text = ExactText {
            value: String::new(),
            limit: length.0,
        };
        text.value
            .try_reserve_exact(length.0)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if text.value.capacity() != length.0 {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        fmt::write(&mut text, arguments).map_err(|_| StdErrorKind::InvalidData)?;
        Ok((text.value, credit))
    }

    /// Format a separately owned result whose lease follows that result's final consumer.
    /// This uses the same original counter; it never constructs a replacement budget.
    pub fn format(&self, arguments: Arguments<'_>) -> StdResult<BackingOwner<String, ByteLease>> {
        let (value, credit) = self.format_parts(arguments)?;
        Ok(BackingOwner::new(value, credit))
    }
}

impl DataLease {
    /// Format a receiving copy only after its complete UTF-8 backing is admitted.
    ///
    /// No temporary message String is constructed. A bounded writer prevents
    /// an inconsistent Display implementation from growing past the measured
    /// size. The caller retains this same receipt through the returned String's
    /// final consumer, or transfers the data to an already admitted receiver.
    pub fn format(&self, arguments: Arguments<'_>) -> StdResult<String> {
        let (value, mut credit) = self.budget().format_parts(arguments)?;
        if let Err(error) = self.merge(&mut credit) {
            drop(value);
            return Err(error);
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocation::Shared;
    use std::{
        cell::Cell,
        fmt::{Display, Formatter, Result as FmtResult},
        future::Future,
        io::{ErrorKind as StdErrorKind, Result as StdResult},
        pin::Pin,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        task::{Context, Poll, Waker},
    };

    /// Refusal creates no receiving copy; recovery and aliases keep the exact same receipt.
    #[test]
    fn formatted_text_refuses_recovers_and_retires_with_the_last_receiving_owner() -> StdResult<()>
    {
        let original = ByteBudget::try_new(256 * 1024)?;
        let baseline = original.used_bytes();
        let receipt = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let source = "界\u{7f}".repeat(1024);
        assert_eq!(
            receipt
                .format(format_args!("native error: {source:?}"))
                .err()
                .map(|error| error.kind()),
            Some(StdErrorKind::OutOfMemory)
        );
        drop(pressure);
        let message = receipt.format(format_args!("native error: {source:?}"))?;
        assert_eq!(message, format!("native error: {source:?}"));
        assert_eq!(message.capacity(), message.len());
        assert_eq!(receipt.bytes(), message.capacity());
        let alias = receipt.clone();
        let owned = BackingOwner::new(message, receipt);
        let retained = original.used_bytes();
        drop(alias);
        assert_eq!(original.used_bytes(), retained);
        let owned = owned.map(|text| (text, 7));
        assert_eq!(owned.1, 7);
        assert_eq!(original.used_bytes(), retained);
        drop(owned);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    /// A changing formatter cannot allocate an unadmitted extension during its write pass.
    #[test]
    fn inconsistent_display_is_rejected_without_growing_receiving_storage() -> StdResult<()> {
        struct Changing(Cell<bool>);
        impl Display for Changing {
            fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
                if self.0.replace(true) {
                    output.write_str("longer")
                } else {
                    output.write_str("x")
                }
            }
        }
        let original = ByteBudget::try_new(4096)?;
        let receipt = DataLease::from(ByteLease::new(original.clone()));
        let baseline = original.used_bytes();
        let value = Changing(Cell::new(false));
        assert_eq!(
            receipt
                .format(format_args!("{value}"))
                .err()
                .map(|error| error.kind()),
            Some(StdErrorKind::InvalidData)
        );
        assert_eq!(receipt.bytes(), 0);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
    /// A real same-domain transfer needs no second reservation even when the counter is full.
    #[test]
    fn received_backing_transfer_is_zero_recharge_and_rejects_another_domain() -> StdResult<()> {
        let original = ByteBudget::try_new(4096)?;
        let foreign = ByteBudget::try_new(4096)?;
        let wrong = DataLease::from(ByteLease::new(foreign.clone()));
        let value = original.format(format_args!("received payload"))?;
        assert_eq!(
            value.transfer(&wrong).err().map(|error| error.kind()),
            Some(StdErrorKind::InvalidInput)
        );
        assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
        assert_eq!(wrong.bytes(), 0);
        let receiving = DataLease::from(ByteLease::new(original.clone()));
        let value = original.format(format_args!("received payload"))?;
        let capacity = value.capacity();
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let used = original.used_bytes();
        let value = value.transfer(&receiving)?;
        assert_eq!(original.used_bytes(), used);
        assert_eq!(receiving.bytes(), capacity);
        drop(value);
        drop(pressure);
        drop(receiving);
        assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
    /// Cancelling either adapter retires captured data before its original receipt.
    #[test]
    fn asynchronous_receiving_adapters_keep_credit_through_payload_drop() -> StdResult<()> {
        struct Payload {
            bytes: Vec<u8>,
            original: ByteBudget,
            baseline: usize,
            observed: Arc<AtomicBool>,
        }
        impl Drop for Payload {
            fn drop(&mut self) {
                self.observed.store(
                    self.original.used_bytes() >= self.bytes.capacity() + self.baseline,
                    Ordering::Release,
                );
            }
        }
        struct Pending(Payload);
        impl Future for Pending {
            type Output = ();
            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
                let _ = &self.0;
                Poll::Pending
            }
        }
        for final_receiver in [false, true] {
            let original = ByteBudget::try_new(4096)?;
            let baseline = original.used_bytes();
            let credit = original.reserve(256).ok_or(StdErrorKind::OutOfMemory)?;
            let observed = Arc::new(AtomicBool::new(false));
            let payload = Payload {
                bytes: vec![0; 256],
                original: original.clone(),
                baseline,
                observed: Arc::clone(&observed),
            };
            let owned = BackingOwner::new(payload, credit);
            let mut context = Context::from_waker(Waker::noop());
            if final_receiver {
                let mut future = Box::pin(owned.consume(Pending));
                assert!(future.as_mut().poll(&mut context).is_pending());
                drop(future);
            } else {
                let mut future = Box::pin(owned.then(Pending));
                assert!(future.as_mut().poll(&mut context).is_pending());
                drop(future);
            }
            assert!(observed.load(Ordering::Acquire));
            assert_eq!(original.used_bytes(), baseline);
        }
        Ok(())
    }
}
