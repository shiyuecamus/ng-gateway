//! Behavioral regressions for the real project storage owner and original domain.
#![forbid(unsafe_code)]

use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, PreparedShared, Shared},
};
use std::{
    io,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

#[test]
fn insufficient_original_quota_never_invokes_large_value_factory() -> io::Result<()> {
    let root = ByteBudget::control_bytes()?;
    let total = root.checked_add(65536).ok_or(io::ErrorKind::OutOfMemory)?;
    let original = ByteBudget::try_new(total)?;
    let mut makes = 0;
    let result = Shared::try_new(&original, || {
        makes += 1;
        [7u8; 131072]
    });
    assert_eq!(
        result.err().map(|error| error.kind()),
        Some(io::ErrorKind::OutOfMemory)
    );
    assert_eq!(makes, 0);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

#[test]
fn abandoned_prepared_storage_returns_the_original_credit() -> io::Result<()> {
    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(1048576)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let original = ByteBudget::try_new(total)?;
    let prepared = PreparedShared::<[u8; 131072]>::try_new(&original)?;
    assert!(original.used_bytes() >= root + 131072);
    drop(prepared);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

/// A non-Clone value verifies the actual publication address at final destruction.
struct Tracked {
    original: ByteBudget,
    published: Arc<AtomicUsize>,
    drops: Arc<AtomicUsize>,
    payload: [u8; 128],
    panic_in_drop: bool,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        assert_eq!(
            self as *const Self as usize,
            self.published.load(Ordering::Acquire)
        );
        assert!(self.original.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        self.drops.fetch_add(1, Ordering::AcqRel);
        assert!(!self.panic_in_drop, "controlled final payload panic");
    }
}

#[test]
fn nonclone_value_and_last_slice_keep_original_storage_and_address() -> io::Result<()> {
    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(1048576)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let original = ByteBudget::try_new(total)?;
    let published = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let owner = Shared::try_new(&original, || Tracked {
        original: original.clone(),
        published: Arc::clone(&published),
        drops: Arc::clone(&drops),
        payload: [29; 128],
        panic_in_drop: false,
    })?;
    published.store(&*owner as *const Tracked as usize, Ordering::Release);
    let charge = original.used_bytes();
    let view = owner.clone().map(|value| &value.payload[127..]);
    let alias = view.clone();
    assert!(Shared::ptr_eq(&view, &alias));
    drop(owner);
    drop(view);
    assert_eq!(original.used_bytes(), charge);
    assert_eq!(&*alias, &[29]);
    assert_eq!(drops.load(Ordering::Acquire), 0);
    drop(alias);
    assert_eq!(drops.load(Ordering::Acquire), 1);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

#[test]
fn last_rejected_projection_returns_credit_without_a_payload_copy() -> io::Result<()> {
    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(1048576)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let original = ByteBudget::try_new(total)?;
    let value = Shared::try_new(&original, || [3u8; 128])?;
    let result: Result<Shared<[u8]>, &'static str> = value.try_map(|_| Err("view refused"));
    assert_eq!(result.err(), Some("view refused"));
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

#[test]
fn unwinding_factory_and_last_projection_retire_the_original_storage() -> io::Result<()> {
    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(1048576)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let original = ByteBudget::try_new(total)?;
    let factory = catch_unwind(AssertUnwindSafe(|| {
        Shared::<[u8; 128]>::try_new(&original, || panic!("controlled factory panic"))
    }));
    assert!(factory.is_err());
    assert_eq!(original.used_bytes(), root);
    let value = Shared::try_new(&original, || [3u8; 128])?;
    let projection = catch_unwind(AssertUnwindSafe(|| {
        value.map::<[u8], _>(|_| panic!("controlled projection panic"))
    }));
    assert!(projection.is_err());
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

#[test]
fn panicking_payload_is_destroyed_at_its_published_address_and_recovers() -> io::Result<()> {
    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(1048576)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let original = ByteBudget::try_new(total)?;
    let published = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let value = Shared::try_new(&original, || Tracked {
        original: original.clone(),
        published: Arc::clone(&published),
        drops: Arc::clone(&drops),
        payload: [31; 128],
        panic_in_drop: true,
    })?;
    published.store(&*value as *const Tracked as usize, Ordering::Release);
    let outcome = catch_unwind(AssertUnwindSafe(|| drop(value)));
    assert!(outcome.is_err());
    assert_eq!(drops.load(Ordering::Acquire), 1);
    assert_eq!(original.used_bytes(), root);
    let recovered = Shared::try_new(&original, || 7usize)?;
    assert_eq!(*recovered, 7);
    drop(recovered);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

#[test]
fn concurrent_last_aliases_return_credit_once() -> io::Result<()> {
    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(1048576)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let original = ByteBudget::try_new(total)?;
    let value = Shared::try_new(&original, || [7usize; 128])?;
    let alias = value.clone();
    let worker = std::thread::spawn(move || drop(alias));
    drop(value);
    worker
        .join()
        .map_err(|_| io::Error::other("alias worker panicked"))?;
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

#[test]
fn exhausted_iterator_still_owns_backing_until_it_is_destroyed() -> io::Result<()> {
    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(1048576)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let original = ByteBudget::try_new(total)?;
    let mut values = Buffer::try_with_capacity(&original, 3)?;
    for index in 0..3 {
        values.try_push_with(|| index as u64)?;
    }
    let mut makes = 0;
    let refusal = values.try_push_with(|| {
        makes += 1;
        0
    });
    assert_eq!(
        refusal.err().map(|error| error.kind()),
        Some(io::ErrorKind::WouldBlock)
    );
    assert_eq!(makes, 0);
    values[0] = 17;
    let charge = original.used_bytes();
    let mut values = values.into_iter();
    assert_eq!(values.next(), Some(17));
    assert_eq!(values.next(), Some(1));
    assert_eq!(values.next(), Some(2));
    assert_eq!(values.next(), None);
    assert_eq!(original.used_bytes(), charge);
    drop(values);
    assert_eq!(original.used_bytes(), root);
    let mut empty = Buffer::<()>::try_with_capacity(&original, 0)?;
    assert_eq!(
        empty.try_push_with(|| ()).err().map(|error| error.kind()),
        Some(io::ErrorKind::WouldBlock)
    );
    Ok(())
}

#[test]
fn buffer_factory_unwind_releases_completed_backing_and_can_retry() -> io::Result<()> {
    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(1048576)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let original = ByteBudget::try_new(total)?;
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        Buffer::try_new(&original, 3, |index| {
            assert!(index != 1, "controlled partial factory panic");
            [3u8; 128]
        })
    }));
    assert!(outcome.is_err());
    assert_eq!(original.used_bytes(), root);
    let recovered = Buffer::try_new(&original, 3, |index| index)?;
    assert_eq!(&*recovered, &[0, 1, 2]);
    drop(recovered);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

#[test]
fn copied_backing_stays_fully_charged_through_a_small_suffix() -> io::Result<()> {
    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(1048576)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let original = ByteBudget::try_new(total)?;
    let value = Shared::try_from_slice(&original, &[7u8; 4096])?;
    let charge = original.used_bytes();
    assert!(charge >= root + 4096);
    let suffix = value.map(|value| &value[4095..]);
    assert_eq!(original.used_bytes(), charge);
    assert_eq!(&*suffix, &[7]);
    drop(suffix);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

#[test]
fn moving_an_unpin_handle_does_not_move_a_non_unpin_payload() -> io::Result<()> {
    struct PinnedValue {
        value: usize,
        _pinned: std::marker::PhantomPinned,
    }
    fn require_unpin<T: Unpin>(_: &T) {}

    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(1048576)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let original = ByteBudget::try_new(total)?;
    let value = Shared::try_new(&original, || PinnedValue {
        value: 31,
        _pinned: std::marker::PhantomPinned,
    })?;
    require_unpin(&value);
    let address = std::ptr::from_ref::<PinnedValue>(&value);
    let moved = Box::new(value);
    assert_eq!(std::ptr::from_ref::<PinnedValue>(&moved), address);
    assert_eq!((**moved).value, 31);
    drop(moved);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}
