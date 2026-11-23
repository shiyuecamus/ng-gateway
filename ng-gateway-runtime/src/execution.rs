//! Explicit application authority minted by the owner that builds its actual runtime.

use crate::admission::ByteBudget;
use std::{fmt, io, num::NonZeroUsize, ptr, sync::atomic::AtomicU8};
use tokio::runtime::{Builder, Handle, Runtime};

// Interior mutability prevents constant merging; only this static's address is used.
static IMAGE: AtomicU8 = AtomicU8::new(0);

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
    pub fn build(builder: &mut Builder, original: ByteBudget) -> io::Result<Self> {
        let runtime = builder.build()?;
        let applied_workers =
            NonZeroUsize::new(runtime.metrics().num_workers()).ok_or(io::ErrorKind::InvalidData)?;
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
    pub fn check_image(&self) -> io::Result<()> {
        if ptr::eq(self.image, &IMAGE) {
            Ok(())
        } else {
            Err(io::ErrorKind::InvalidInput.into())
        }
    }

    /// Require the caller's entered executor to match this context within the same image.
    pub fn ensure_current(&self) -> io::Result<()> {
        self.check_image()?;
        let current = Handle::try_current().map_err(|_| io::ErrorKind::NotConnected)?;
        if current.id() == self.handle.id() {
            Ok(())
        } else {
            Err(io::ErrorKind::InvalidInput.into())
        }
    }
}

impl fmt::Debug for RuntimeContext {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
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

    #[test]
    fn context_rejects_foreign_executor_and_image_before_handoff() -> io::Result<()> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let foreign = ByteBudget::try_new(original.limit())?;
        let first =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original.clone())?;
        let second =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), foreign.clone())?;
        assert!(
            matches!(first.context().ensure_current(), Err(error) if error.kind()==io::ErrorKind::NotConnected)
        );
        {
            let _entered = second.runtime().enter();
            assert!(
                matches!(first.context().ensure_current(), Err(error) if error.kind()==io::ErrorKind::InvalidInput)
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
                matches!(forged_image.ensure_current(), Err(error) if error.kind()==io::ErrorKind::InvalidInput)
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
