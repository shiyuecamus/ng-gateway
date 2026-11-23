//! Shared native values retain their original admission through their final observer.

use super::{DecodeScope, Decoded};
use crate::{EncodingResult, Error, StatusCode};
use ng_gateway_runtime::admission::ByteBudget;
use std::{fmt, ops::Deref, sync::Arc};

/// An immutable admitted value shared without cloning its backing or allocation credit.
/// Raw `Arc` and `Weak` handles cannot escape this owner.
/// Final retirement moves `T` out of its shared block before destroying it.
/// Inline secrets must use admitted stable indirection before publication.
pub struct SharedDecoded<T> {
    // None exists only inside consuming conversion or destruction, never in a live owner.
    inner: Option<Arc<Decoded<T>>>,
}

impl<T> SharedDecoded<T> {
    /// Build actual data in the original scope and retain its credit through the final observer.
    /// The factory/captures retire before the scope on rejection or unwinding.
    pub fn build(
        scope: DecodeScope,
        build: impl FnOnce(&DecodeScope) -> EncodingResult<T>,
    ) -> EncodingResult<Self> {
        let value = build(&scope)?;
        Ok(Self {
            inner: Some(Arc::new(scope.finish(value))),
        })
    }

    fn owner(&self) -> &Arc<Decoded<T>> {
        match &self.inner {
            Some(owner) => owner,
            // Safe callers cannot observe self after its private consuming transition.
            None => unreachable!("A consumed shared decoded owner cannot be borrowed"),
        }
    }

    /// Borrow the original byte domain without detaching the value's credit.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.owner().allocation_budget()
    }

    /// Compare the original domain identity rather than equivalent numeric limits.
    pub fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        self.owner().is_admitted_by(budget)
    }

    /// Test whether both observers retain the same actual immutable allocation.
    pub fn ptr_eq(this: &Self, other: &Self) -> bool {
        Arc::ptr_eq(this.owner(), other.owner())
    }

    /// Share a projected payload without detaching its original data credit.
    /// New payload backing, including a Box, must be admitted before this projection.
    pub(crate) fn map<U>(value: Decoded<U>, project: impl FnOnce(U) -> T) -> Self {
        Self {
            inner: Some(Arc::new(value.map(project))),
        }
    }
}

impl<T> From<Decoded<T>> for SharedDecoded<T> {
    fn from(value: Decoded<T>) -> Self {
        Self::map(value, std::convert::identity)
    }
}

impl<T> TryFrom<SharedDecoded<T>> for Decoded<T> {
    type Error = Error;

    fn try_from(mut value: SharedDecoded<T>) -> EncodingResult<Self> {
        let inner = value.inner.take().ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Shared decoded owner is already consumed",
            )
        })?;
        let decoded = match Arc::try_unwrap(inner) {
            Ok(decoded) => decoded,
            Err(inner) => {
                // Retire this observer through the same into_inner protocol as every other one.
                value.inner = Some(inner);
                return Err(Error::new(
                    StatusCode::BadInvalidState,
                    "Shared decoded value still has another observer",
                ));
            }
        };
        Ok(decoded)
    }
}

impl<T> Drop for SharedDecoded<T> {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            // Every observer uses into_inner: its concurrent last-owner guarantee matters.
            // The Arc block retires first, then T, then the original ByteLease.
            drop(Arc::into_inner(inner));
        }
    }
}

impl<T> Clone for SharedDecoded<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Some(Arc::clone(self.owner())),
        }
    }
}

impl<T> AsRef<T> for SharedDecoded<T> {
    fn as_ref(&self) -> &T {
        self.owner().as_ref().as_ref()
    }
}

impl<T> Deref for SharedDecoded<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.as_ref()
    }
}

impl<T: fmt::Debug> fmt::Debug for SharedDecoded<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.owner().fmt(formatter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::DecodeScope;
    use std::{
        future::{pending, Future},
        panic::{catch_unwind, AssertUnwindSafe},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Barrier,
        },
        task::{Context, Poll, Waker},
        thread,
    };

    // Deliberately not Clone: sharing must never require a deep-copy implementation.
    struct Tracked {
        backing: Vec<u8>,
        budget: ByteBudget,
        drops: Arc<AtomicUsize>,
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            assert!(
                self.budget.used_bytes()
                    >= self.backing.capacity() + ByteBudget::control_bytes().expect("root layout")
            );
            self.drops.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn tracked(budget: &ByteBudget, drops: &Arc<AtomicUsize>) -> EncodingResult<Decoded<Tracked>> {
        let scope = DecodeScope::new(budget);
        scope.reserve_array::<u8>(64)?;
        let mut backing = Vec::with_capacity(64);
        backing.extend_from_slice(&[7; 8]);
        Ok(scope.finish(Tracked {
            backing,
            budget: budget.clone(),
            drops: Arc::clone(drops),
        }))
    }

    #[test]
    fn shared_decoded_shares_at_full_payload_quota_without_private_layout_charge(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(64).expect("test quota total"))
                .expect("test budget admission")
        };
        let drops = Arc::new(AtomicUsize::new(0));
        let owner = SharedDecoded::from(tracked(&budget, &drops)?);
        assert_eq!(budget.used_bytes(), budget.limit());
        assert_eq!(drops.load(Ordering::Acquire), 0);
        drop(owner);
        assert_eq!(drops.load(Ordering::Acquire), 1);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn shared_decoded_clone_retains_nonclone_backing_and_exact_original_domain(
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
        let drops = Arc::new(AtomicUsize::new(0));
        let owner = SharedDecoded::from(tracked(&budget, &drops)?);
        let bytes = budget.used_bytes();
        let peer = owner.clone();
        assert!(SharedDecoded::ptr_eq(&owner, &peer));
        assert_eq!(owner.backing.as_ptr(), peer.backing.as_ptr());
        assert_eq!(budget.used_bytes(), bytes);
        assert!(owner.is_admitted_by(&budget));
        assert!(!owner.is_admitted_by(&foreign));
        drop(owner);
        assert_eq!(peer.backing.as_slice(), [7; 8]);
        assert_eq!(budget.used_bytes(), bytes);
        assert_eq!(drops.load(Ordering::Acquire), 0);
        drop(peer);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(drops.load(Ordering::Acquire), 1);
        Ok(())
    }

    #[test]
    fn shared_decoded_unique_extraction_preserves_backing_and_refunds_only_dead_owner(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let drops = Arc::new(AtomicUsize::new(0));
        let owner = SharedDecoded::from(tracked(&budget, &drops)?);
        let peer = owner.clone();
        let pointer = peer.backing.as_ptr();
        let bytes = budget.used_bytes();
        assert!(
            matches!(Decoded::try_from(owner), Err(e) if e.status() == StatusCode::BadInvalidState)
        );
        assert_eq!(budget.used_bytes(), bytes);
        assert_eq!(drops.load(Ordering::Acquire), 0);
        let extracted = Decoded::try_from(peer)?;
        assert_eq!(extracted.backing.as_ptr(), pointer);
        assert!(ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            extracted.allocation_budget(),
            &budget
        ));
        assert_eq!(
            budget.used_bytes(),
            64 + ByteBudget::control_bytes().expect("root layout")
        );
        drop(extracted);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(drops.load(Ordering::Acquire), 1);
        Ok(())
    }

    #[test]
    fn shared_decoded_repeated_share_extract_preserves_exact_payload_credit() -> EncodingResult<()>
    {
        let bytes = 64;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(bytes).expect("test quota total"))
                .expect("test budget admission")
        };
        let drops = Arc::new(AtomicUsize::new(0));
        let mut value = tracked(&budget, &drops)?;
        let pointer = value.backing.as_ptr();
        for _ in 0..64 {
            let owner = SharedDecoded::from(value);
            assert_eq!(
                budget.used_bytes(),
                bytes + ByteBudget::control_bytes().expect("root layout")
            );
            value = Decoded::try_from(owner)?;
            assert_eq!(value.backing.as_ptr(), pointer);
            assert_eq!(
                budget.used_bytes(),
                64 + ByteBudget::control_bytes().expect("root layout")
            );
        }
        drop(value);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(drops.load(Ordering::Acquire), 1);
        Ok(())
    }

    #[repr(align(128))]
    struct Aligned([u8; 1]);

    #[test]
    fn shared_decoded_overaligned_inline_value_needs_no_payload_credit() -> EncodingResult<()> {
        let exact = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root).expect("test budget admission")
        };
        let value = SharedDecoded::from(DecodeScope::new(&exact).finish(Aligned([9])));
        assert_eq!(value.0, [9]);
        assert_eq!(
            std::ptr::from_ref(value.as_ref()) as usize % std::mem::align_of::<Aligned>(),
            0
        );
        assert_eq!(
            exact.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        drop(value);
        assert_eq!(
            exact.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn shared_decoded_concurrent_final_observers_retire_one_payload_with_live_credit(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let drops = Arc::new(AtomicUsize::new(0));
        let owner = SharedDecoded::from(tracked(&budget, &drops)?);
        let barrier = Arc::new(Barrier::new(9));
        thread::scope(|scope| {
            for _ in 0..8 {
                let observer = owner.clone();
                let ready = Arc::clone(&barrier);
                scope.spawn(move || {
                    ready.wait();
                    drop(observer);
                });
            }
            drop(owner);
            assert_eq!(drops.load(Ordering::Acquire), 0);
            barrier.wait();
        });
        assert_eq!(drops.load(Ordering::Acquire), 1);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn shared_decoded_cancelled_future_retains_credit_until_last_external_observer(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let drops = Arc::new(AtomicUsize::new(0));
        let owner = SharedDecoded::from(tracked(&budget, &drops)?);
        let observer = owner.clone();
        let bytes = budget.used_bytes();
        let mut future = Box::pin(async move {
            pending::<()>().await;
            drop(owner);
        });
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(future.as_mut().poll(&mut context), Poll::Pending));
        drop(future);
        assert_eq!(budget.used_bytes(), bytes);
        assert_eq!(drops.load(Ordering::Acquire), 0);
        drop(observer);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(drops.load(Ordering::Acquire), 1);
        Ok(())
    }

    #[test]
    fn shared_decoded_inline_factory_needs_no_private_metadata_admission() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        let called = AtomicUsize::new(0);
        let result = SharedDecoded::build(DecodeScope::new(&budget), |_| {
            called.fetch_add(1, Ordering::AcqRel);
            Ok([0_u8; 16])
        });
        let value = result.expect("inline shared value has no variable backing");
        assert_eq!(value.as_ref(), &[0_u8; 16]);
        assert_eq!(called.load(Ordering::Acquire), 1);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }

    #[test]
    fn shared_decoded_failed_factory_drops_payload_before_original_credit() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let drops = Arc::new(AtomicUsize::new(0));
        let result = SharedDecoded::<Tracked>::build(DecodeScope::new(&budget), |scope| {
            scope.reserve_array::<u8>(64)?;
            let _payload = Tracked {
                backing: Vec::with_capacity(64),
                budget: budget.clone(),
                drops: Arc::clone(&drops),
            };
            Err(Error::new(
                StatusCode::BadDecodingError,
                "test factory failure",
            ))
        });
        assert!(matches!(result, Err(error) if error.status()==StatusCode::BadDecodingError));
        assert_eq!(drops.load(Ordering::Acquire), 1);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    struct PanicsOnDrop(ByteBudget, Vec<u8>);

    impl Drop for PanicsOnDrop {
        fn drop(&mut self) {
            assert_eq!(self.1.as_slice(), &[7]);
            assert!(self.0.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
            panic!("test payload destructor after shared block retirement");
        }
    }

    #[test]
    fn shared_decoded_payload_panic_cannot_leak_or_release_credit_before_destructor(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&budget);
        scope.reserve_array::<u8>(1)?;
        let owner = SharedDecoded::from(scope.finish(PanicsOnDrop(budget.clone(), vec![7])));
        assert!(catch_unwind(AssertUnwindSafe(|| drop(owner))).is_err());
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
