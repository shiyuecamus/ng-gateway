//! Fallible SDK-owned storage charged to the original byte domain.
#![forbid(unsafe_code)]

pub mod mutable;

use crate::admission::{ByteBudget, ByteLease, DataLease};
use fallible_collections::FallibleBox;
use owning_ref::OwningRef;
use std::{
    alloc::Layout,
    any::Any,
    error::Error as StdError,
    fmt::{Debug, Display, Formatter, Result as FmtResult},
    future::Future,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    ops::{Deref, DerefMut},
    sync::atomic::AtomicUsize,
    vec::IntoIter,
};
use triomphe::{Arc, UniqueArc};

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

struct Allocation {
    data: Option<Box<dyn Any + Send + Sync>>,
    credit: Option<ByteLease>,
}

/// Both physical allocations are staged before the producing operation starts.
pub struct PreparedShared<T> {
    owner: UniqueArc<Allocation>,
    backing: Box<Option<T>>,
    credit: ByteLease,
}

impl<T> PreparedShared<T> {
    /// Complete physical charge for the local shared control and typed backing.
    pub fn bytes() -> StdResult<usize> {
        let (layout, _) = Layout::new::<AtomicUsize>()
            .extend(Layout::new::<Allocation>())
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        layout
            .pad_to_align()
            .size()
            .checked_add(Layout::new::<Option<T>>().size())
            .ok_or_else(|| StdErrorKind::OutOfMemory.into())
    }

    /// Admit both actual controls in the same host budget before constructing the payload.
    pub fn try_new(budget: &ByteBudget) -> StdResult<Self> {
        let credit = budget
            .reserve(Self::bytes()?)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let owner = UniqueArc::try_new(Allocation {
            data: None,
            credit: None,
        })
        .map_err(|_| StdErrorKind::OutOfMemory)?;
        let backing = <Box<Option<T>> as FallibleBox<_>>::try_new(None)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        Ok(Self {
            owner,
            backing,
            credit,
        })
    }
}

impl<T: Send + Sync + 'static> PreparedShared<T> {
    /// Initialize and project both previously admitted allocations.
    pub fn initialize(self, value: T) -> StdResult<Shared<T>> {
        let Self {
            mut owner,
            mut backing,
            credit,
        } = self;
        *backing = Some(value);
        owner.data = Some(backing);
        owner.credit = Some(credit);
        let view = OwningRef::new(owner.shareable()).map(|owner| {
            match owner
                .data
                .as_deref()
                .and_then(|data| data.downcast_ref::<Option<T>>())
                .and_then(Option::as_ref)
            {
                Some(value) => value,
                None => unreachable!("the allocation contains the initialized concrete value"),
            }
        });
        Ok(Shared { view: Some(view) })
    }
}

struct Finalizer(Option<Arc<Allocation>>);

impl Drop for Finalizer {
    fn drop(&mut self) {
        if let Some(mut owner) = self.0.take().and_then(Arc::into_unique) {
            let credit = owner.credit.take();
            drop(owner);
            drop(credit);
        }
    }
}

/// A projected view keeps both original allocations live across clones.
pub struct Shared<T: ?Sized + 'static> {
    view: Option<OwningRef<'static, Arc<Allocation>, T>>,
}

impl<T: ?Sized + 'static> Shared<T> {
    fn view(&self) -> &OwningRef<'static, Arc<Allocation>, T> {
        match &self.view {
            Some(view) => view,
            None => unreachable!("a consumed owner has no accessible view"),
        }
    }

    /// Compare actual shared owners independently of their projections.
    pub fn ptr_eq(left: &Self, right: &Self) -> bool {
        Arc::ptr_eq(left.view().as_owner(), right.view().as_owner())
    }

    /// Exact charge for the physical control and payload held by this view.
    pub fn retained_bytes(&self) -> usize {
        self.receipt().bytes()
    }

    /// Verify the original domain of this shared storage.
    pub fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        self.receipt().is_admitted_by(budget)
    }

    fn receipt(&self) -> &ByteLease {
        match self.view().as_owner().credit.as_ref() {
            Some(credit) => credit,
            None => unreachable!("a published allocation retains its original byte charge"),
        }
    }

    fn into_view(mut self) -> OwningRef<'static, Arc<Allocation>, T> {
        match self.view.take() {
            Some(view) => view,
            None => unreachable!("a consumed owner cannot be projected"),
        }
    }

    /// Project the same owner without moving its physical payload.
    pub fn map<U: ?Sized + 'static>(
        self,
        project: impl for<'a> FnOnce(&'a T) -> &'a U,
    ) -> Shared<U> {
        let view = self.into_view();
        let finalizer = Finalizer(Some(Arc::clone(view.as_owner())));
        let projected = view.map(project);
        drop(finalizer);
        Shared {
            view: Some(projected),
        }
    }

    /// Transfer the same live allocation into a borrowed projection.
    pub fn try_map<U: ?Sized + 'static, E>(
        self,
        project: impl for<'a> FnOnce(&'a T) -> Result<&'a U, E>,
    ) -> Result<Shared<U>, E> {
        let view = self.into_view();
        let finalizer = Finalizer(Some(Arc::clone(view.as_owner())));
        let projected = view.try_map(project)?;
        drop(finalizer);
        Ok(Shared {
            view: Some(projected),
        })
    }
}

impl<T: ?Sized + 'static> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self {
            view: Some(self.view().clone()),
        }
    }
}

impl<T: ?Sized + 'static> Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.view()
    }
}

impl<T: ?Sized + 'static> Drop for Shared<T> {
    fn drop(&mut self) {
        if let Some(view) = self.view.take() {
            drop(Finalizer(Some(view.into_owner())));
        }
    }
}

impl<T: Send + Sync + 'static> Shared<T> {
    /// Invoke the factory after admitting the actual payload and its shared control.
    pub fn try_new(budget: &ByteBudget, make: impl FnOnce() -> T) -> StdResult<Self> {
        PreparedShared::try_new(budget)?.initialize(make())
    }
}

impl<T: Copy + Send + Sync + 'static> Shared<[T]> {
    /// Copy a finite slice through admitted backing.
    pub fn try_from_slice(original: &ByteBudget, values: &[T]) -> StdResult<Self> {
        let buffer = Buffer::try_new(original, values.len(), |index| values[index])?;
        Shared::try_new(original, || buffer).map(|owner| owner.map(|buffer| &buffer[..]))
    }
}

impl<T> Debug for PreparedShared<T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("PreparedShared")
            .finish_non_exhaustive()
    }
}

impl<T: Debug + ?Sized + 'static> Debug for Shared<T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        Debug::fmt(&**self, formatter)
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
