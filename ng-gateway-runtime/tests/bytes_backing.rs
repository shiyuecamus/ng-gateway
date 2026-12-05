//! Public Bytes APIs preserve admitted data through aliases, growth and cancellation.
#![forbid(unsafe_code)]

use bytes::Bytes;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{mutable::Mutable, BackingOwner},
};
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Barrier,
    },
    thread,
};

/// Observe the same pinned payload and live admission in normal and unwinding destruction.
struct PinnedPayload {
    data: [u8; 8],
    budget: ByteBudget,
    published: Arc<AtomicUsize>,
    drops: Arc<AtomicUsize>,
    panic_in_ref: bool,
    panic_in_drop: bool,
}

impl AsRef<[u8]> for PinnedPayload {
    fn as_ref(&self) -> &[u8] {
        self.published
            .store(ptr::from_ref(self) as usize, Ordering::Release);
        assert!(!self.panic_in_ref, "controlled payload projection panic");
        &self.data
    }
}

impl Drop for PinnedPayload {
    fn drop(&mut self) {
        assert_eq!(
            self.published.load(Ordering::Acquire),
            ptr::from_ref(self) as usize
        );
        assert_eq!(self.budget.used_bytes(), self.budget.limit());
        self.drops.fetch_add(1, Ordering::AcqRel);
        assert!(!self.panic_in_drop, "controlled payload destructor panic");
    }
}

#[test]
fn pinned_payload_and_original_credit_survive_projection_and_destructor_unwind() -> StdResult<()> {
    for (panic_in_ref, panic_in_drop) in [(false, false), (true, false), (false, true)] {
        let baseline = ByteBudget::control_bytes()?;
        let budget = ByteBudget::try_new(baseline + 8)?;
        let credit = budget.reserve(8).ok_or(StdErrorKind::OutOfMemory)?;
        let drops = Arc::new(AtomicUsize::new(0));
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let bytes = Bytes::from_owner(BackingOwner::new(
                PinnedPayload {
                    data: *b"abcdefgh",
                    budget: budget.clone(),
                    published: Arc::new(AtomicUsize::new(0)),
                    drops: Arc::clone(&drops),
                    panic_in_ref,
                    panic_in_drop,
                },
                credit,
            ));
            let slice = bytes.slice(2..6);
            let alias = slice.clone();
            drop(bytes);
            drop(slice);
            assert_eq!(&alias[..], b"cdef");
            assert_eq!(drops.load(Ordering::Acquire), 0);
            drop(alias);
        }));
        assert_eq!(outcome.is_err(), panic_in_ref || panic_in_drop);
        assert_eq!(drops.load(Ordering::Acquire), 1);
        assert_eq!(budget.used_bytes(), baseline);
    }
    Ok(())
}

#[test]
fn empty_mutable_buffer_can_grow_in_its_original_domain() -> StdResult<()> {
    let baseline = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(baseline + 8)?;
    let mut buffer = Mutable::with_capacity(&budget, 0)?;
    assert_eq!(budget.used_bytes(), baseline);
    buffer.extend(b"abcdefgh")?;
    let bytes = buffer.freeze();
    assert_eq!(bytes.as_ref(), b"abcdefgh");
    assert_eq!(budget.used_bytes(), baseline + 8);
    drop(bytes);
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[test]
fn mutable_splits_and_frozen_slices_retain_original_payload_without_copying() -> StdResult<()> {
    let baseline = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(baseline + 128)?;
    let mut buffer = Mutable::with_capacity(&budget, 128)?;
    buffer.extend(&[7; 64])?;
    let pointer = buffer.as_slice().as_ptr();
    let prefix = buffer.split_to(32)?.freeze();
    assert_eq!(prefix.as_ptr(), pointer);
    let suffix = buffer.freeze();
    assert_eq!(suffix.as_ptr(), pointer.wrapping_add(32));
    let last = prefix.slice(31..);
    drop(prefix);
    drop(suffix);
    assert_eq!(budget.used_bytes(), baseline + 128);
    assert_eq!(last.as_ref(), &[7]);
    drop(last);
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[test]
fn growth_refuses_before_copy_and_recovers_after_the_old_alias_is_released() -> StdResult<()> {
    let baseline = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(baseline + 96)?;
    let mut buffer = Mutable::with_capacity(&budget, 64)?;
    buffer.extend(&[3; 64])?;
    let alias = buffer.split_to(32)?.freeze();
    let pointer = buffer.as_slice().as_ptr();
    assert!(
        matches!(buffer.extend(&[5; 32]), Err(error) if error.kind() == StdErrorKind::OutOfMemory)
    );
    assert_eq!(buffer.as_slice(), &[3; 32]);
    assert_eq!(buffer.as_slice().as_ptr(), pointer);
    assert_eq!(budget.used_bytes(), baseline + 64);
    drop(alias);
    buffer.extend(&[5; 32])?;
    assert_eq!(buffer.len(), 64);
    assert_eq!(budget.used_bytes(), baseline + 64);
    drop(buffer);
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[test]
fn admitted_replacement_holds_both_backings_until_their_last_consumers() -> StdResult<()> {
    let baseline = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(baseline + 96)?;
    let mut buffer = Mutable::with_capacity(&budget, 32)?;
    buffer.extend(&[11; 32])?;
    let old = buffer.split_to(16)?.freeze();
    buffer.extend(&[13; 32])?;
    assert_eq!(budget.used_bytes(), baseline + 32 + 48);
    let current = buffer.freeze();
    assert_eq!(&current[..16], &[11; 16]);
    assert_eq!(&current[16..], &[13; 32]);
    drop(current);
    assert_eq!(budget.used_bytes(), baseline + 32);
    drop(old);
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[test]
fn concurrent_final_aliases_release_the_original_credit_once() -> StdResult<()> {
    let baseline = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(baseline + 256)?;
    let credit = budget.reserve(256).ok_or(StdErrorKind::OutOfMemory)?;
    let mut data = Vec::new();
    data.try_reserve_exact(256)
        .map_err(|_| StdErrorKind::OutOfMemory)?;
    data.extend_from_slice(&[19; 256]);
    let pointer = data.as_ptr();
    let bytes = Bytes::from_owner(BackingOwner::new(data, credit));
    assert_eq!(bytes.as_ptr(), pointer);
    let barrier = Arc::new(Barrier::new(3));
    thread::scope(|scope| {
        for _ in 0..2 {
            let alias = bytes.clone();
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                drop(alias);
            });
        }
        drop(bytes);
        assert_eq!(budget.used_bytes(), baseline + 256);
        barrier.wait();
    });
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}
