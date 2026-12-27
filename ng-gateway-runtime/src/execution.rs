//! Explicit application authority minted by the owner that builds its actual runtime.

use crate::admission::ByteBudget;
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    num::NonZeroUsize,
    ptr,
    sync::atomic::AtomicU8,
};
use tokio::runtime::{Builder, Handle, Runtime};

// Interior mutability prevents constant merging; only this static's address is used.
static IMAGE: AtomicU8 = AtomicU8::new(0);

/// Installation composition authority. Business owners receive attenuated categories;
/// a category cannot recover its parent or borrow another component's unused quota.
#[derive(Clone, Debug)]
pub struct ProcessMemory {
    managed: ByteBudget,
    runtime: ByteBudget,
    models: ByteBudget,
}

impl ProcessMemory {
    /// Create one true aggregate ceiling and a separately capped runtime category.
    pub fn with_limits(managed_bytes: usize, runtime_bytes: usize) -> StdResult<Self> {
        if runtime_bytes > managed_bytes {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let managed = ByteBudget::try_new(managed_bytes)?;
        let runtime = managed.category(runtime_bytes)?;
        let models = managed.category(managed_bytes)?;
        Ok(Self {
            managed,
            runtime,
            models,
        })
    }

    /// Original host execution and ordinary request-backing category.
    pub fn runtime(&self) -> &ByteBudget {
        &self.runtime
    }

    /// Converted driver models outlive request and scheduler storage. Every
    /// generation, including staged replacements, shares this process account.
    pub fn models(&self) -> &ByteBudget {
        &self.models
    }

    /// Mint an installation category. Every allocation is charged to the same global account.
    pub fn category(&self, limit: usize) -> StdResult<ByteBudget> {
        self.managed.category(limit)
    }

    /// Mint a process-funded category whose ceiling also includes its own physical control.
    pub fn total_category(&self, limit: usize) -> StdResult<ByteBudget> {
        self.managed.total_category(limit)
    }

    /// Protect bounded recovery capacity at installation time, including against aggregate saturation.
    pub fn reserved_category(&self, limit: usize) -> StdResult<ByteBudget> {
        self.managed.reserved_category(limit)
    }

    /// Actual managed usage includes all category backing, queued work and retained generations.
    pub fn usage(&self) -> (usize, usize) {
        (self.managed.used_bytes(), self.managed.limit())
    }
}

impl From<ByteBudget> for ProcessMemory {
    /// A standalone executor may dedicate its entire original domain to a component.
    fn from(original: ByteBudget) -> Self {
        Self {
            managed: original.clone(),
            models: original.clone(),
            runtime: original,
        }
    }
}

/// Own the runtime which established one application domain and applied worker policy.
pub struct RuntimeOwner {
    runtime: Runtime,
    context: RuntimeContext,
}

/// Immutable authority derived from a successfully built runtime, never from arbitrary parts.
///
/// A handle does not keep its runtime alive. The outer lifecycle must retain and drain
/// its actual Runtime owner; this context proves provenance and execution affinity only.
#[derive(Clone)]
pub struct RuntimeContext {
    handle: Handle,
    original: ByteBudget,
    applied_workers: NonZeroUsize,
    image: &'static AtomicU8,
}

impl RuntimeOwner {
    /// Build the actual runtime before minting its inseparable application context.
    pub fn build(builder: &mut Builder, original: ByteBudget) -> StdResult<Self> {
        let runtime = builder.build()?;
        let applied_workers =
            NonZeroUsize::new(runtime.metrics().num_workers()).ok_or(StdErrorKind::InvalidData)?;
        let context = RuntimeContext {
            handle: runtime.handle().clone(),
            original,
            applied_workers,
            image: &IMAGE,
        };
        Ok(Self { runtime, context })
    }

    /// Borrow the native runtime while this lifecycle owns it.
    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    /// Borrow the context minted with this exact runtime.
    pub fn context(&self) -> &RuntimeContext {
        &self.context
    }
}

/// Transfer the original pair into an existing runtime lifecycle such as Actix System.
impl From<RuntimeOwner> for (Runtime, RuntimeContext) {
    fn from(owner: RuntimeOwner) -> Self {
        (owner.runtime, owner.context)
    }
}

impl RuntimeContext {
    /// Borrow the actual executor chosen by the runtime owner.
    pub fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Borrow the same original application allocation domain.
    pub fn allocation_budget(&self) -> &ByteBudget {
        &self.original
    }

    /// Read the applied topology instead of rereading environment or configuration.
    pub fn worker_threads(&self) -> NonZeroUsize {
        self.applied_workers
    }

    /// Runtime IDs are image-local; reject a context minted by another runtime image first.
    pub fn check_image(&self) -> StdResult<()> {
        if ptr::eq(self.image, &IMAGE) {
            Ok(())
        } else {
            Err(StdErrorKind::InvalidInput.into())
        }
    }

    /// Require the caller's entered executor to match this context within the same image.
    pub fn ensure_current(&self) -> StdResult<()> {
        self.check_image()?;
        let current = Handle::try_current().map_err(|_| StdErrorKind::NotConnected)?;
        if current.id() == self.handle.id() {
            Ok(())
        } else {
            Err(StdErrorKind::InvalidInput.into())
        }
    }
}

impl Debug for RuntimeContext {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output
            .debug_struct("RuntimeContext")
            .field("handle", &self.handle)
            .field("original", &self.original)
            .field("applied_workers", &self.applied_workers)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{ErrorKind as StdErrorKind, Result as StdResult};

    #[test]
    fn sibling_and_nested_allocations_cannot_escape_the_original_process_limit() -> StdResult<()> {
        let memory = ProcessMemory::with_limits(8192, 2048)?;
        let peer = memory.category(8192)?;
        let attenuated = ProcessMemory::from(memory.runtime().clone());
        let nested = attenuated.category(8192)?;
        let before = memory.usage().0;
        let under_runtime = nested.reserve(1024).ok_or(StdErrorKind::OutOfMemory)?;
        assert!(nested.reserve(1024).is_none());
        assert_eq!(nested.used_bytes(), 1024);
        let other_bytes = memory.usage().1 - before - under_runtime.bytes();
        let saturated = peer.reserve(other_bytes).ok_or(StdErrorKind::OutOfMemory)?;
        assert_eq!(memory.usage(), (8192, 8192));
        assert!(nested.reserve(1).is_none());
        assert_eq!(nested.used_bytes(), under_runtime.bytes());
        drop(attenuated);
        drop(nested);
        assert_eq!(memory.usage(), (8192, 8192));
        drop(saturated);
        assert_eq!(memory.usage().0, before + under_runtime.bytes());
        drop(under_runtime);
        assert!(memory.usage().0 < before);
        Ok(())
    }

    #[test]
    fn repair_reservation_survives_ordinary_process_saturation() -> StdResult<()> {
        let memory = ProcessMemory::with_limits(8192, 8192)?;
        let baseline = memory.usage().0;
        let repair = memory.reserved_category(1024)?;
        let ordinary = memory
            .runtime()
            .reserve(8192 - memory.usage().0)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let living = repair.reserve(1024).ok_or(StdErrorKind::OutOfMemory)?;
        assert!(repair.reserve(1).is_none());
        assert!(memory.runtime().reserve(1).is_none());
        drop(repair);
        assert_eq!(memory.usage().0, 8192);
        drop(living);
        assert!(memory.usage().0 < 8192 - 1024);
        drop(ordinary);
        assert_eq!(memory.usage().0, baseline);
        Ok(())
    }

    #[test]
    fn context_rejects_foreign_executor_and_image_before_handoff() -> StdResult<()> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let foreign = ByteBudget::try_new(original.limit())?;
        let first =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original.clone())?;
        let second =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), foreign.clone())?;
        assert!(
            matches!(first.context().ensure_current(), Err(error) if error.kind()==StdErrorKind::NotConnected)
        );
        {
            let _entered = second.runtime().enter();
            assert!(
                matches!(first.context().ensure_current(), Err(error) if error.kind()==StdErrorKind::InvalidInput)
            );
            second.context().ensure_current()?;
        }
        {
            let _entered = first.runtime().enter();
            first.context().ensure_current()?;
            static FOREIGN_IMAGE: AtomicU8 = AtomicU8::new(0);
            let mut forged_image = first.context().clone();
            forged_image.image = &FOREIGN_IMAGE;
            assert!(
                matches!(forged_image.ensure_current(), Err(error) if error.kind()==StdErrorKind::InvalidInput)
            );
        }
        let (runtime, context): (Runtime, RuntimeContext) = first.into();
        assert!(context.allocation_budget().is_same_domain(&original));
        assert!(!context.allocation_budget().is_same_domain(&foreign));
        runtime.block_on(async { context.ensure_current() })?;
        assert_eq!(
            context.worker_threads().get(),
            runtime.metrics().num_workers()
        );
        Ok(())
    }
}
