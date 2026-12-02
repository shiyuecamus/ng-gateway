//! One process-resident library runtime bound to its host's original byte owner.

use crate::admission::ByteBudget;
use maitake_sync::{blocking::Mutex, spin::Spinlock};
use std::{
    io,
    num::{NonZeroU64, NonZeroUsize},
};
use tokio::runtime::{Builder, Handle, Runtime};

/// Supply an in-process domain to the runtime ownership regressions.
#[cfg(test)]
struct Bootstrap {
    /// Retain the caller's exact process owner throughout the native call.
    original: ByteBudget,
    /// Applied worker topology captured by the existing host process owner.
    worker_threads: NonZeroUsize,
}

#[cfg(test)]
impl Bootstrap {
    /// Capture the original domain and its already-applied worker policy without allocation.
    pub fn new(original: ByteBudget, worker_threads: NonZeroUsize) -> Self {
        Self {
            original,
            worker_threads,
        }
    }

    /// Borrow the original owner without constructing a library-local quota.
    pub fn budget(&self) -> &ByteBudget {
        &self.original
    }

    /// Native creation uses this applied count instead of rereading process environment.
    pub const fn worker_threads(&self) -> NonZeroUsize {
        self.worker_threads
    }
}

/// Matching original domain and executor minted only by this library's initialized owner.
#[derive(Clone, Debug)]
pub struct LibraryBinding {
    handle: Handle,
    original: ByteBudget,
}

impl LibraryBinding {
    /// Borrow the actual library executor without requiring native TLS on the caller thread.
    pub fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Borrow the original host domain retained by the initialized library.
    pub fn budget(&self) -> &ByteBudget {
        &self.original
    }
}

/// Native code remains resident, so its runtime and original owner do too.
/// Initialization failure is sticky, matching the host image registration fence.
pub struct LibraryRuntime {
    /// Only try-lock access is permitted; a contending caller never waits or spins
    /// while the initialization owner builds native resources.
    state: Mutex<State, Spinlock>,
}

/// Inline static state needs no separate heap control or replacement budget.
struct State {
    /// Even a failed native startup permanently binds the original identity.
    original: Option<(BindingOrigin, NonZeroUsize)>,
    /// The actual runtime is never substituted by a host-thread TLS lookup.
    runtime: Option<Runtime>,
    /// Preserve native errno or the exact error kind without an owned diagnostic.
    failure: Option<(io::ErrorKind, Option<i32>)>,
}

enum BindingOrigin {
    #[cfg(test)]
    Cohort(ByteBudget),
    Native(NonZeroU64),
}

impl BindingOrigin {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            #[cfg(test)]
            (Self::Cohort(left), Self::Cohort(right)) => left.is_same_domain(right),
            (Self::Native(left), Self::Native(right)) => left == right,
            #[cfg(test)]
            _ => false,
        }
    }
}

impl LibraryRuntime {
    /// Prepare an unbound static owner without allocating or starting threads.
    pub const fn new() -> Self {
        Self {
            state: Mutex::new_with_raw_mutex(
                State {
                    original: None,
                    runtime: None,
                    failure: None,
                },
                Spinlock::new(),
            ),
        }
    }

    /// Bind once to the original domain and applied policy before native startup.
    /// Equal limits in a different owner never authorize reuse or rebinding.
    /// A concurrent state access returns `WouldBlock` before binding or construction.
    #[cfg(test)]
    fn initialize(&self, bootstrap: &Bootstrap, name: &'static str) -> io::Result<LibraryBinding> {
        self.start(
            BindingOrigin::Cohort(bootstrap.budget().clone()),
            bootstrap.budget(),
            bootstrap.worker_threads(),
            name,
        )
    }

    /// Fix process-resident execution to a host generation without retaining a
    /// new argument after all active factory and instance owners have retired.
    pub(crate) fn initialize_native(
        &self,
        original: &ByteBudget,
        generation: NonZeroU64,
        workers: NonZeroUsize,
        name: &'static str,
    ) -> io::Result<LibraryBinding> {
        self.start(BindingOrigin::Native(generation), original, workers, name)
    }

    fn start(
        &self,
        origin: BindingOrigin,
        original: &ByteBudget,
        workers: NonZeroUsize,
        name: &'static str,
    ) -> io::Result<LibraryBinding> {
        let mut state = self.state.try_lock().ok_or(io::ErrorKind::WouldBlock)?;
        match state.original.as_ref() {
            Some((bound, applied)) if !bound.matches(&origin) || *applied != workers => {
                return Err(io::ErrorKind::InvalidInput.into())
            }
            Some(_) => {}
            None => state.original = Some((origin, workers)),
        }
        if let Some(runtime) = &state.runtime {
            return Ok(LibraryBinding {
                handle: runtime.handle().clone(),
                original: original.clone(),
            });
        }
        if let Some((kind, errno)) = state.failure {
            return Err(errno.map_or_else(|| kind.into(), io::Error::from_raw_os_error));
        }
        match Builder::new_multi_thread()
            .worker_threads(workers.get())
            .thread_name(name)
            .enable_all()
            .build()
        {
            Ok(runtime) => {
                let handle = runtime.handle().clone();
                state.runtime = Some(runtime);
                Ok(LibraryBinding {
                    handle,
                    original: original.clone(),
                })
            }
            Err(error) => {
                state.failure = Some((error.kind(), error.raw_os_error()));
                Err(error)
            }
        }
    }
}

impl Default for LibraryRuntime {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        allocation::Shared,
        error::{NorthwardError, NorthwardResult},
        ffi::runtime_aware::RuntimeAwarePluginFactory,
        northward::{NorthwardInitContext, Plugin, PluginConfig, PluginFactory},
    };

    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    /// Busy startup cannot spin, bind another owner, or consume its allocation credit.
    #[test]
    fn concurrent_state_access_refuses_before_binding_and_recovers_after_release() -> io::Result<()>
    {
        let original = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let runtime = LibraryRuntime::new();
        let held = runtime
            .state
            .try_lock()
            .ok_or_else(|| io::Error::other("new runtime state unexpectedly busy"))?;
        assert!(matches!(
            runtime.initialize(&Bootstrap::new(original.clone(), NonZeroUsize::MIN), "busy-native-state"),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock
        ));
        assert!(runtime.state.try_lock().is_none());
        assert!(held.original.is_none() && held.runtime.is_none() && held.failure.is_none());
        assert_eq!(
            original.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        drop(held);
        let handle = runtime.initialize(
            &Bootstrap::new(original.clone(), NonZeroUsize::MIN),
            "released-native-state",
        )?;
        assert!(handle.budget().is_same_domain(&original));
        assert!(runtime
            .state
            .try_lock()
            .is_some_and(|state| state.runtime.is_some()));
        drop(handle);
        drop(runtime);
        assert_eq!(
            original.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// No protocol work is needed to observe actual concrete factory allocation.
    struct Factory;

    #[async_trait::async_trait]
    impl PluginFactory for Factory {
        async fn create_plugin(
            &self,
            _: NorthwardInitContext,
        ) -> NorthwardResult<Shared<dyn Plugin>> {
            Err(NorthwardError::NotConnected)
        }
        fn convert_plugin_config(
            &self,
            _: serde_json::Value,
        ) -> NorthwardResult<Arc<dyn PluginConfig>> {
            Err(NorthwardError::NotConnected)
        }
        fn validate_config_transition(
            &self,
            _: &dyn PluginConfig,
            _: &dyn PluginConfig,
        ) -> NorthwardResult<()> {
            Err(NorthwardError::NotConnected)
        }
    }

    /// Outer/inner refusal never invokes make, and all copied factory views retain credit.
    #[test]
    fn both_factory_controls_precede_make_and_last_alias_retires_original_credit() -> io::Result<()>
    {
        let original = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let runtime = LibraryRuntime::new();
        let handle = runtime.initialize(
            &Bootstrap::new(original.clone(), NonZeroUsize::MIN),
            "factory-owned",
        )?;
        let baseline = original.used_bytes();
        let factory = RuntimeAwarePluginFactory::try_new(handle.clone(), 1, || Factory)?;
        let complete = original.used_bytes() - baseline;
        assert!(complete > 0);
        let alias = factory.clone();
        drop(factory);
        assert_eq!(original.used_bytes(), baseline + complete);
        drop(alias);
        assert_eq!(original.used_bytes(), baseline);
        for allowance in 0..complete {
            let occupied = original
                .reserve(original.limit() - baseline - allowance)
                .ok_or(io::ErrorKind::OutOfMemory)?;
            let called = AtomicBool::new(false);
            let result = RuntimeAwarePluginFactory::try_new(handle.clone(), 1, || {
                called.store(true, Ordering::Release);
                Factory
            });
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::OutOfMemory));
            assert!(!called.load(Ordering::Acquire));
            drop(occupied);
            assert_eq!(original.used_bytes(), baseline);
        }
        let foreign = ByteBudget::try_new(original.limit())?;
        assert!(matches!(runtime.initialize(
            &Bootstrap::new(foreign.clone(), NonZeroUsize::MIN), "foreign-factory-domain"
        ), Err(error) if error.kind()==io::ErrorKind::InvalidInput));
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let host = Builder::new_current_thread().build()?;
        {
            let _entered = host.enter();
            let factory = RuntimeAwarePluginFactory::try_new(handle.clone(), 1, || Factory)?;
            drop(factory);
        }
        drop(host);
        for capacity in [0, usize::MAX] {
            let called = AtomicBool::new(false);
            let result = RuntimeAwarePluginFactory::try_new(handle.clone(), capacity, || {
                called.store(true, Ordering::Release);
                Factory
            });
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidInput));
            assert!(!called.load(Ordering::Acquire));
            assert_eq!(original.used_bytes(), baseline);
        }
        drop(handle);
        drop(runtime);
        assert_eq!(
            original.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Non-UTF8 native path bytes keep one physical backing through mapped aliases.
    #[test]
    fn copied_path_storage_retains_original_credit_until_its_last_view() -> io::Result<()> {
        let original = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let owner = Shared::<[u8]>::try_from_slice(&original, &[0xff, 0, b'a', 0x80])?;
        let address = owner.as_ptr();
        let alias = owner.clone();
        let view = owner.map(|bytes| &bytes[1..]);
        assert_eq!(view.as_ptr(), address.wrapping_add(1));
        assert_eq!(&*view, &[0, b'a', 0x80]);
        let charged = original.used_bytes();
        assert!(charged > 4);
        drop(alias);
        assert_eq!(original.used_bytes(), charged);
        drop(view);
        assert_eq!(
            original.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Every data/control quota cutoff rolls back physical staging in its own domain.
    #[test]
    fn copied_path_partial_allocation_refusal_recovers_the_original_domain() -> io::Result<()> {
        let reference = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let value = Shared::<[u8]>::try_from_slice(&reference, &[1, 2, 3, 4])?;
        let complete = reference.used_bytes() - ByteBudget::control_bytes().expect("root layout");
        drop(value);
        for limit in 0..complete {
            let original = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(limit).expect("test quota total"))
                    .expect("test budget admission")
            };
            let result = Shared::<[u8]>::try_from_slice(&original, &[1, 2, 3, 4]);
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::OutOfMemory));
            assert_eq!(
                original.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
        let original = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(complete).expect("test quota total"))
                .expect("test budget admission")
        };
        let value = Shared::<[u8]>::try_from_slice(&original, &[1, 2, 3, 4])?;
        assert_eq!(
            original.used_bytes(),
            complete + ByteBudget::control_bytes().expect("root layout")
        );
        drop(value);
        assert_eq!(
            original.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A recorded native error remains sticky; this projects State, not an OS failure trigger.
    #[test]
    fn recorded_initialization_failure_preserves_identity_and_native_error() -> io::Result<()> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let bootstrap = Bootstrap::new(original.clone(), NonZeroUsize::MIN);
        let runtime = LibraryRuntime::new();
        let saved = io::Error::from_raw_os_error(5);
        {
            let mut state = runtime.state.try_lock().ok_or(io::ErrorKind::WouldBlock)?;
            state.original = Some((BindingOrigin::Cohort(original.clone()), NonZeroUsize::MIN));
            state.failure = Some((saved.kind(), saved.raw_os_error()));
        }
        for _ in 0..2 {
            let error = runtime
                .initialize(&bootstrap, "recorded-native-error")
                .err()
                .ok_or_else(|| io::Error::other("recorded initialization failure was replaced"))?;
            assert_eq!(error.kind(), saved.kind());
            assert_eq!(error.raw_os_error(), saved.raw_os_error());
        }
        let foreign = ByteBudget::try_new(original.limit())?;
        assert!(matches!(runtime.initialize(
            &Bootstrap::new(foreign, NonZeroUsize::MIN), "recorded-native-error"
        ), Err(error) if error.kind()==io::ErrorKind::InvalidInput));
        assert!(runtime
            .state
            .try_lock()
            .is_some_and(|state| state.runtime.is_none()));
        Ok(())
    }

    /// Actual runtime and copied handles retain the same original allocation owner.
    #[test]
    fn initialized_runtime_reuses_exact_domain_and_applied_workers() -> io::Result<()> {
        let original = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let runtime = LibraryRuntime::new();
        let first = runtime.initialize(
            &Bootstrap::new(original.clone(), NonZeroUsize::MIN),
            "native-owned",
        )?;
        let second = runtime.initialize(
            &Bootstrap::new(original.clone(), NonZeroUsize::MIN),
            "ignored-replacement",
        )?;
        assert!(
            first.budget().is_same_domain(&original) && second.budget().is_same_domain(&original)
        );
        assert_eq!(first.handle().id(), second.handle().id());
        assert_eq!(first.handle().metrics().num_workers(), 1);
        assert!(runtime
            .state
            .try_lock()
            .is_some_and(|state| state.runtime.is_some()));
        let foreign = ByteBudget::try_new(original.limit()).expect("test budget admission");
        assert!(
            matches!(runtime.initialize(&Bootstrap::new(foreign.clone(), NonZeroUsize::MIN), "native-owned"), Err(error) if error.kind() == io::ErrorKind::InvalidInput)
        );
        let changed_workers = Bootstrap::new(
            original.clone(),
            NonZeroUsize::new(2).ok_or(io::ErrorKind::InvalidInput)?,
        );
        assert!(matches!(
            runtime.initialize(&changed_workers, "native-owned"),
            Err(error) if error.kind() == io::ErrorKind::InvalidInput
        ));
        drop(first);
        drop(second);
        drop(runtime);
        assert_eq!(
            original.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Native runtimes reproduce the applied parent topology without a fresh environment read.
    #[test]
    fn native_workers_follow_the_applied_parent_policy() -> io::Result<()> {
        for workers in [1, 2] {
            let original = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                    .expect("test budget admission")
            };
            let parent = Builder::new_multi_thread()
                .worker_threads(workers)
                .build()?;
            let applied = NonZeroUsize::new(parent.handle().metrics().num_workers())
                .ok_or(io::ErrorKind::InvalidInput)?;
            let bootstrap = Bootstrap::new(original.clone(), applied);
            let native = LibraryRuntime::new();
            let handle = native.initialize(&bootstrap, "parent-policy-native")?;
            assert_eq!(handle.handle().metrics().num_workers(), workers);
            assert!(handle.budget().is_same_domain(&original));
            drop(handle);
            drop(native);
            drop(parent);
            assert_eq!(
                original.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
        Ok(())
    }
}
