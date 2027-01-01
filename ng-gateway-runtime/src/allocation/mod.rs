//! Safe original-domain storage with one strong owner per published view.
#![forbid(unsafe_code)]

use crate::admission::{ByteBudget, ByteLease, DataLease};
use owning_ref::OwningRef;
use std::{
    alloc::Layout,
    any::Any,
    error::Error as StdError,
    fmt::{Debug, Display, Formatter, Result as FmtResult},
    future::Future,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    ops::{Deref, DerefMut, Range},
    sync::atomic::AtomicUsize,
    vec::IntoIter,
};
use triomphe::{Arc as StorageArc, UniqueArc};
use unsize::{CoerceUnsize, Coercion};

/// Keep payload and its original admission or publication together through every Bytes alias.
///
/// Field order destroys the actual data before its retained responsibility, including unwind.
/// Private Bytes control allocations are infrastructure and are not application payload charges.
/// Native implementations remain protected by the process-resident image registry.
#[derive(Debug)]
pub struct BackingOwner<T, R> {
    data: T,
    _retained: R,
}

impl<T, R> BackingOwner<T, R> {
    /// Transfer already admitted storage without copying or changing its original domain.
    pub fn new(data: T, retained: R) -> Self {
        Self {
            data,
            _retained: retained,
        }
    }

    /// Borrow the same responsibility while admitting a receiving representation.
    pub fn retained(&self) -> &R {
        &self._retained
    }

    /// Move the data through a synchronous receiver without detaching its owner.
    /// Any additional backing must be admitted before the transform creates it.
    pub fn map<U>(self, transform: impl FnOnce(T) -> U) -> BackingOwner<U, R> {
        let Self { data, _retained } = self;
        let data = transform(data);
        BackingOwner::new(data, _retained)
    }

    /// Keep responsibility through the actual asynchronous receiver, including cancellation.
    /// The receiving future retires before the retained owner on every exit path.
    pub async fn then<U, F>(self, receive: impl FnOnce(T) -> F) -> BackingOwner<U, R>
    where
        F: Future<Output = U>,
    {
        let Self { data, _retained } = self;
        let data = receive(data).await;
        BackingOwner::new(data, _retained)
    }

    /// Finish this input's responsibility only after a real receiving boundary retires it.
    /// The receiver must consume the input backing or transfer it into an independently
    /// admitted owner before completion; its returned value carries separate responsibility.
    pub async fn consume<U, F>(self, receive: impl FnOnce(T) -> F) -> U
    where
        F: Future<Output = U>,
    {
        let Self { data, _retained } = self;
        let result = receive(data).await;
        drop(_retained);
        result
    }
}

impl<T> BackingOwner<T, ByteLease> {
    /// Transfer already-admitted backing into the same original receiving receipt without recharging.
    /// The receiver must retain that receipt through the returned data's final consumer.
    pub fn transfer(self, receiving: &DataLease) -> StdResult<T> {
        let Self {
            data,
            _retained: mut credit,
        } = self;
        if let Err(error) = receiving.merge(&mut credit) {
            drop(data);
            return Err(error);
        }
        Ok(data)
    }
}

impl<T, R> Deref for BackingOwner<T, R> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl<T: Display, R> Display for BackingOwner<T, R> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        Display::fmt(&self.data, formatter)
    }
}

impl<T: StdError + 'static, R: Debug> StdError for BackingOwner<T, R> {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.data)
    }
}

impl<T: AsRef<[u8]>, R> AsRef<[u8]> for BackingOwner<T, R> {
    fn as_ref(&self) -> &[u8] {
        self.data.as_ref()
    }
}

/// Source-bound triomphe 0.1.17 ArcInner<T> repr(C) layout, including alignment.
fn shared_layout<T>() -> StdResult<Layout> {
    Layout::new::<AtomicUsize>()
        .extend(Layout::new::<T>())
        .map(|(layout, _)| layout.pad_to_align())
        .map_err(|_| StdErrorKind::OutOfMemory.into())
}

/// The receipt is taken only by the selected unique owner before in-place destruction.
#[repr(C)]
struct Allocation<T> {
    receipt: Option<ByteLease>,
    value: T,
}

/// The erased adapter preserves access to the original receipt without moving its payload.
trait AllocationOwner: Send + Sync {
    fn value(&self) -> &dyn Any;
    fn receipt_bytes(&self) -> Option<usize>;
    fn is_admitted_by(&self, original: &ByteBudget) -> bool;
    fn take_receipt(&mut self) -> Option<ByteLease>;
}

impl<T: Any + Send + Sync> AllocationOwner for Allocation<T> {
    fn value(&self) -> &dyn Any {
        &self.value
    }
    fn receipt_bytes(&self) -> Option<usize> {
        self.receipt.as_ref().map(ByteLease::bytes)
    }
    fn is_admitted_by(&self, original: &ByteBudget) -> bool {
        self.receipt
            .as_ref()
            .is_some_and(|receipt| receipt.is_admitted_by(original))
    }
    fn take_receipt(&mut self) -> Option<ByteLease> {
        self.receipt.take()
    }
}

/// Select one final owner and free its sized control before dropping Allocation.
struct Finalizer(Option<StorageArc<dyn AllocationOwner>>);

impl Drop for Finalizer {
    // Repeated paired measurements identified the cross-crate call on every
    // clone/drop cycle; expose this exact destructor to the caller's optimizer.
    fn drop(&mut self) {
        let Some(owner) = self.0.take() else {
            return;
        };
        let Some(mut unique) = StorageArc::into_unique(owner) else {
            return;
        };
        let receipt = unique.take_receipt();
        drop(unique);
        drop(receipt);
    }
}

/// Unpublished physical storage, admitted before an asynchronous constructor.
pub struct PreparedShared<T> {
    // An unpublished cell is physically freed before its stack-owned receipt.
    value: UniqueArc<Allocation<Option<T>>>,
    receipt: ByteLease,
}

impl<T> PreparedShared<T> {
    pub(crate) fn storage_bytes() -> StdResult<usize> {
        Ok(shared_layout::<Allocation<Option<T>>>()?.size())
    }

    /// Admit the exact layout and return actual allocator NULL as an I/O error.
    pub fn try_new(original: &ByteBudget) -> StdResult<Self> {
        let bytes = Self::storage_bytes()?;
        let receipt = original.reserve(bytes).ok_or(StdErrorKind::OutOfMemory)?;
        let value = UniqueArc::try_new(Allocation {
            receipt: None,
            value: None,
        })
        .map_err(|_| StdErrorKind::OutOfMemory)?;
        Ok(Self { value, receipt })
    }
}

impl<T: Send + Sync + 'static> PreparedShared<T> {
    /// Publish one initialized stable payload without exposing a foreign Arc.
    pub fn initialize(mut self, value: T) -> StdResult<Shared<T>> {
        self.value.value = Some(value);
        let Self { mut value, receipt } = self;
        value.receipt = Some(receipt);
        let owner = value.shareable().unsize(Coercion!(to dyn AllocationOwner));
        // This projection is internal: the private implementation always returns
        // the initialized Option<T>. It invokes no caller code, so a temporary
        // alias/finalizer is needed only by the public mapping operations below.
        let value = OwningRef::new(owner).map(|owner| {
            match owner
                .value()
                .downcast_ref::<Option<T>>()
                .and_then(Option::as_ref)
            {
                Some(value) => value,
                None => {
                    unreachable!("the private initialized allocation preserves its concrete type")
                }
            }
        });
        Ok(Shared { value: Some(value) })
    }
}

impl<T> Debug for PreparedShared<T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("PreparedShared")
            .finish_non_exhaustive()
    }
}

/// A stable owned projection whose clone touches only the real final owner.
///
/// Stored destructors must remain safe to send after any projection:
///
/// ```compile_fail
/// use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
/// use std::rc::Rc;
/// let original = ByteBudget::try_new(ByteBudget::control_bytes().expect("test root layout").checked_add(4096).expect("test quota total")).expect("test budget admission");
/// let _owner = Shared::try_new(&original, || Rc::new(7usize));
/// ```
///
/// A projected value cannot erase a borrowed destructor input:
///
/// ```compile_fail
/// use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
/// struct Borrowed<'a>(&'a str, usize);
/// let original = ByteBudget::try_new(ByteBudget::control_bytes().expect("test root layout").checked_add(4096).expect("test quota total")).expect("test budget admission");
/// let text = String::from("retained borrowed destructor input");
/// let _view = Shared::try_new(&original, || Borrowed(&text, 7))
///     .map(|owner| owner.map(|value| &value.1));
/// ```
pub struct Shared<T: ?Sized + 'static> {
    /// None exists only while consuming or destroying this private handle.
    value: Option<OwningRef<'static, StorageArc<dyn AllocationOwner>, T>>,
}

// Moving this handle moves only its owned projection and reference-control
// pointer. The initialized value remains at its original allocation address.
impl<T: ?Sized + 'static> Unpin for Shared<T> {}

impl<T: ?Sized + 'static> Shared<T> {
    /// A live publicly usable handle always has its initialized owned projection.
    fn view(&self) -> &OwningRef<'static, StorageArc<dyn AllocationOwner>, T> {
        match &self.value {
            Some(value) => value,
            None => unreachable!("consumed shared handle is not publicly accessible"),
        }
    }

    /// Consume the private handle without dropping its live final owner.
    fn into_view(mut self) -> OwningRef<'static, StorageArc<dyn AllocationOwner>, T> {
        match self.value.take() {
            Some(value) => value,
            None => unreachable!("consumed shared handle is not publicly accessible"),
        }
    }

    /// Compare actual final-owner identities independently of their projections.
    pub fn ptr_eq(left: &Self, right: &Self) -> bool {
        StorageArc::ptr_eq(left.view().as_owner(), right.view().as_owner())
    }

    /// Exact original receipt for this shared payload/control pair.
    /// Independently admitted nested backing retains its own separate receipts.
    pub fn retained_bytes(&self) -> usize {
        match self.view().as_owner().receipt_bytes() {
            Some(bytes) => bytes,
            None => unreachable!("published shared storage retains its original receipt"),
        }
    }

    /// Verify this physical shared control/payload domain through any projection.
    /// Independently allocated nested backing must preserve its own admission.
    pub fn is_admitted_by(&self, original: &ByteBudget) -> bool {
        self.view().as_owner().is_admitted_by(original)
    }

    /// Keep the same storage and destructor across a field, trait or slice view.
    pub fn map<U: ?Sized + 'static, F>(self, view: F) -> Shared<U>
    where
        F: for<'a> FnOnce(&'a T) -> &'a U,
    {
        let value = self.into_view();
        let finalizer = Finalizer(Some(StorageArc::clone(value.as_owner())));
        let value = value.map(view);
        drop(finalizer);
        Shared { value: Some(value) }
    }

    /// Preserve original credit through a refused or unwinding last projection.
    pub fn try_map<U: ?Sized + 'static, E, F>(self, view: F) -> Result<Shared<U>, E>
    where
        F: for<'a> FnOnce(&'a T) -> Result<&'a U, E>,
    {
        let value = self.into_view();
        let finalizer = Finalizer(Some(StorageArc::clone(value.as_owner())));
        let value = value.try_map(view)?;
        drop(finalizer);
        Ok(Shared { value: Some(value) })
    }
}

impl<T: Send + Sync + 'static> Shared<T> {
    /// Invoke a value factory only after complete physical storage is admitted.
    pub fn try_new<F>(original: &ByteBudget, make: F) -> StdResult<Self>
    where
        F: FnOnce() -> T,
    {
        let prepared = PreparedShared::try_new(original)?;
        prepared.initialize(make())
    }
}

impl<T: Copy + Send + Sync + 'static> Shared<[T]> {
    /// Copy fixed backing only after admission in the same original domain.
    /// Every projected slice retains the complete backing and both controls.
    pub fn try_from_slice(original: &ByteBudget, values: &[T]) -> StdResult<Self> {
        let buffer = Buffer::try_new(original, values.len(), |index| values[index])?;
        Shared::try_new(original, || buffer).map(|owner| owner.map(|buffer| &buffer[..]))
    }
}

impl<T: ?Sized + 'static> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self {
            value: Some(self.view().clone()),
        }
    }
}

impl<T: ?Sized + 'static> Deref for Shared<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.view()
    }
}

impl<T: Debug + ?Sized + 'static> Debug for Shared<T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        Debug::fmt(&**self, formatter)
    }
}

impl<T: ?Sized + 'static> Drop for Shared<T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            drop(Finalizer(Some(value.into_owner())));
        }
    }
}

/// Admitted backing whose standard Vec is destroyed before its original lease.
#[derive(Debug)]
pub struct Buffer<T> {
    /// Private storage exposes only explicitly admitted replacement growth.
    values: Vec<T>,
    /// Field order retains credit through element destruction and backing free.
    lease: Option<ByteLease>,
    /// The observed count remains finite even for zero-sized elements.
    limit: usize,
}

impl<T> Default for Buffer<T> {
    fn default() -> Self {
        Self {
            values: Vec::new(),
            lease: None,
            limit: 0,
        }
    }
}

impl<T> Buffer<T> {
    /// Move the same physical Vec into an original-domain receiving data receipt.
    /// The receiver must retain that receipt through the final actual Vec consumer.
    pub fn transfer(self, receiving: &DataLease) -> StdResult<Vec<T>> {
        let Self { values, lease, .. } = self;
        if let Some(mut lease) = lease {
            if let Err(error) = receiving.merge(&mut lease) {
                drop(values);
                return Err(error);
            }
        }
        Ok(values)
    }

    /// Return the admitted element limit, including the finite limit for zero-sized values.
    pub fn capacity(&self) -> usize {
        self.limit
    }

    /// Return the actual credit retained by the allocated array.
    pub fn admitted_bytes(&self) -> usize {
        self.lease.as_ref().map_or(0, ByteLease::bytes)
    }

    /// Admit complete replacement backing while retaining the old array and its credit.
    /// A failed growth keeps every existing value, allocation and receipt unchanged.
    pub fn try_grow_capacity(&mut self, original: &ByteBudget, capacity: usize) -> StdResult<()> {
        if self
            .lease
            .as_ref()
            .is_some_and(|lease| !lease.is_admitted_by(original))
        {
            return Err(StdErrorKind::InvalidInput.into());
        }
        if capacity <= self.limit {
            return Ok(());
        }
        let mut replacement = Self::try_with_capacity(original, capacity)?;
        replacement.values.append(&mut self.values);
        drop(mem::replace(self, replacement));
        Ok(())
    }

    /// Admit and allocate the complete array before invoking element factories.
    pub fn try_new<F>(original: &ByteBudget, len: usize, mut make: F) -> StdResult<Self>
    where
        F: FnMut(usize) -> T,
    {
        let mut buffer = Self::try_with_capacity(original, len)?;
        for index in 0..len {
            buffer.values.push(make(index));
        }
        Ok(buffer)
    }

    /// Admit and allocate fixed backing before invoking any element factory.
    pub fn try_with_capacity(original: &ByteBudget, len: usize) -> StdResult<Self> {
        let layout = Layout::array::<T>(len).map_err(|_| StdErrorKind::OutOfMemory)?;
        let lease = original
            .reserve(layout.size())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut values = Vec::new();
        values
            .try_reserve_exact(len)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if mem::size_of::<T>() != 0 && values.capacity() != len {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        Ok(Self {
            values,
            lease: Some(lease),
            limit: len,
        })
    }

    /// Remove values in place while keeping the entire original backing charged.
    /// Remaining elements retain their relative order for binary search.
    pub fn retain(&mut self, keep: impl FnMut(&T) -> bool) {
        self.values.retain(keep);
    }

    /// Remove an exact contiguous span without visiting its prefix or reducing
    /// the charge for the still-allocated backing. Reject invalid bounds before mutation.
    pub fn try_remove_range(&mut self, range: Range<usize>) -> StdResult<()> {
        if range.start > range.end || range.end > self.values.len() {
            return Err(StdErrorKind::InvalidInput.into());
        }
        drop(self.values.drain(range));
        Ok(())
    }

    /// Invoke the factory only within admitted storage; never grow or retry it.
    pub fn try_push_with(&mut self, make: impl FnOnce() -> T) -> StdResult<()> {
        if self.values.len() >= self.limit {
            return Err(StdErrorKind::WouldBlock.into());
        }
        self.values.push(make());
        Ok(())
    }
}

impl<T: PartialEq> Buffer<T> {
    /// Remove adjacent duplicates without changing the admitted physical array capacity.
    pub fn dedup(&mut self) {
        self.values.dedup();
    }
}

impl<T> Deref for Buffer<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.values
    }
}

impl<T> DerefMut for Buffer<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.values
    }
}

/// Owned extraction retains allocated backing through exhaustion and final drop.
#[derive(Debug)]
pub struct BufferIntoIter<T> {
    /// Standard IntoIter retains the full array allocation until destruction.
    values: IntoIter<T>,
    /// Original credit is returned after that actual backing has been freed.
    _lease: Option<ByteLease>,
}

impl<T> Iterator for BufferIntoIter<T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        self.values.next()
    }
}

impl<T> IntoIterator for Buffer<T> {
    type Item = T;
    type IntoIter = BufferIntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        let Self { values, lease, .. } = self;
        BufferIntoIter {
            values: values.into_iter(),
            _lease: lease,
        }
    }
}

#[cfg(test)]
mod buffer_growth_tests {
    use super::*;
    use std::{
        io::{ErrorKind as StdErrorKind, Result as StdResult},
        mem,
    };

    #[test]
    fn removing_a_range_keeps_order_and_charge_and_rejects_invalid_bounds() -> StdResult<()> {
        let original = ByteBudget::try_new(1024)?;
        let initial = original.used_bytes();
        let mut rows = Buffer::try_new(&original, 5, |position| position)?;
        let charge = original.used_bytes();
        assert!(rows.try_remove_range(1..6).is_err());
        let start = rows.len();
        assert!(rows.try_remove_range(start..2).is_err());
        assert_eq!(&*rows, &[0, 1, 2, 3, 4]);
        rows.try_remove_range(1..4)?;
        assert_eq!(&*rows, &[0, 4]);
        assert_eq!(charge, original.used_bytes());
        drop(rows);
        assert_eq!(initial, original.used_bytes());
        Ok(())
    }

    /// Replacement refusal preserves old values and credit, then exact same-domain growth recovers.
    #[test]
    fn buffer_growth_admits_old_plus_new_and_rejects_foreign_domains() -> StdResult<()> {
        let original = ByteBudget::try_new(1024)?;
        let root = original.used_bytes();
        let mut buffer = Buffer::try_new(&original, 2, |_| 7u64)?;
        assert_eq!(buffer.admitted_bytes(), original.used_bytes() - root);
        let pointer = buffer.as_ptr();
        let held = original
            .reserve(original.limit() - original.used_bytes() - 31)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let before = original.used_bytes();
        assert!(buffer
            .try_grow_capacity(&original, 4)
            .is_err_and(|error| error.kind() == StdErrorKind::OutOfMemory));
        assert_eq!(buffer.as_ptr(), pointer);
        assert_eq!(&*buffer, &[7, 7]);
        assert_eq!(original.used_bytes(), before);
        assert_eq!(buffer.admitted_bytes(), 2 * mem::size_of::<u64>());
        drop(held);
        let foreign = ByteBudget::try_new(1024)?;
        assert!(buffer
            .try_grow_capacity(&foreign, 4)
            .is_err_and(|error| error.kind() == StdErrorKind::InvalidInput));
        buffer.try_grow_capacity(&original, 4)?;
        assert_eq!(buffer.capacity(), 4);
        assert_eq!(&*buffer, &[7, 7]);
        assert_eq!(buffer.admitted_bytes(), 4 * mem::size_of::<u64>());
        assert_eq!(original.used_bytes(), root + buffer.admitted_bytes());
        buffer.dedup();
        assert_eq!(&*buffer, &[7]);
        assert_eq!(original.used_bytes(), root + buffer.admitted_bytes());
        drop(buffer);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }
}

/// Receiving byte storage preserves the original allocation through mutable and frozen aliases.
pub mod mutable;
