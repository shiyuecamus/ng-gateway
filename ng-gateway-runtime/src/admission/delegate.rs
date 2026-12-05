//! Local accounting handles for a domain whose counter lives behind an adapter.

use fallible_collections::FallibleBox;
use std::{
    alloc::Layout,
    any::Any,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem::MaybeUninit,
    sync::atomic::AtomicUsize,
};
use triomphe::{Arc as StorageArc, UniqueArc};

/// A retained handle to another owner's exact byte domain.
///
/// The adapter keeps that owner live and provides synchronous charge operations.
/// It has no authority to construct a substitute counter on refusal.
pub trait ByteBudgetDelegate: Send + Sync + 'static {
    /// Read the original domain's limit and current aggregate charge.
    fn usage(&self) -> (usize, usize);

    /// Compare retained handles to the same accounting domain.
    fn same_domain(&self, other: &Self) -> bool;

    /// Reserve bytes before a local owner allocates or retains backing.
    fn reserve(&self, bytes: usize) -> bool;

    /// Return bytes whose original backing has already retired.
    fn relinquish(&self, bytes: usize);
}

trait RetainedDelegate: Send + Sync {
    fn usage(&self) -> (usize, usize);
    fn same_origin(&self, other: &dyn RetainedDelegate) -> bool;
    fn as_any(&self) -> &dyn Any;
    fn reserve(&self, bytes: usize) -> bool;
    fn relinquish(&self, bytes: usize);
    fn retire(self: Box<Self>, bytes: usize);
}

impl<D: ByteBudgetDelegate> RetainedDelegate for D {
    fn usage(&self) -> (usize, usize) {
        ByteBudgetDelegate::usage(self)
    }

    fn same_origin(&self, other: &dyn RetainedDelegate) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|other| self.same_domain(other))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn reserve(&self, bytes: usize) -> bool {
        ByteBudgetDelegate::reserve(self, bytes)
    }

    fn relinquish(&self, bytes: usize) {
        ByteBudgetDelegate::relinquish(self, bytes);
    }

    fn retire(self: Box<Self>, bytes: usize) {
        // The moved value keeps the provider alive after the box backing has freed.
        let delegate = {
            let owned = self;
            *owned
        };
        ByteBudgetDelegate::relinquish(&delegate, bytes);
    }
}

struct Control {
    delegate: Option<Box<dyn RetainedDelegate>>,
    bytes: usize,
}

/// Shared local projections keep one retained provider until the last charge ends.
#[derive(Clone)]
pub(super) struct DelegatedBudget(Option<StorageArc<Control>>);

impl DelegatedBudget {
    pub(super) fn new<D: ByteBudgetDelegate>(delegate: D) -> StdResult<Self> {
        let bytes = Layout::new::<AtomicUsize>()
            .extend(Layout::new::<Control>())
            .ok()
            .and_then(|(layout, _)| layout.pad_to_align().size().checked_add(size_of::<D>()))
            .ok_or(StdErrorKind::OutOfMemory)?;
        if !ByteBudgetDelegate::reserve(&delegate, bytes) {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let preparation = (|| {
            let control = UniqueArc::try_new(Control {
                delegate: None,
                bytes,
            })
            .map_err(|_| StdErrorKind::OutOfMemory)?;
            // Preserve the retained delegate on allocator refusal so it can return credit.
            let storage = <Box<MaybeUninit<D>> as FallibleBox<_>>::try_new(MaybeUninit::uninit())
                .map_err(|_| StdErrorKind::OutOfMemory)?;
            Ok::<_, StdErrorKind>((control, storage))
        })();
        let Ok((mut control, storage)) = preparation else {
            ByteBudgetDelegate::relinquish(&delegate, bytes);
            return Err(StdErrorKind::OutOfMemory.into());
        };
        control.delegate = Some(Box::write(storage, delegate));
        Ok(Self(Some(control.shareable())))
    }

    fn delegate(&self) -> &dyn RetainedDelegate {
        match self
            .0
            .as_ref()
            .and_then(|control| control.delegate.as_deref())
        {
            Some(delegate) => delegate,
            None => unreachable!("live budget handles retain an installed delegate"),
        }
    }

    pub(super) fn usage(&self) -> (usize, usize) {
        self.delegate().usage()
    }

    pub(super) fn same_domain(&self, other: &Self) -> bool {
        self.delegate().same_origin(other.delegate())
    }

    pub(super) fn reserve(&self, bytes: usize) -> bool {
        self.delegate().reserve(bytes)
    }

    pub(super) fn relinquish(&self, bytes: usize) {
        self.delegate().relinquish(bytes);
    }
}

impl Drop for DelegatedBudget {
    fn drop(&mut self) {
        if let Some(mut control) = self.0.take().and_then(StorageArc::into_unique) {
            let bytes = control.bytes;
            let delegate = control.delegate.take();
            drop(control);
            if let Some(delegate) = delegate {
                delegate.retire(bytes);
            }
        }
    }
}
