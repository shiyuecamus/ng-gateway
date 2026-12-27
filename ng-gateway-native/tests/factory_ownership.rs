//! Test the SDK factory boundary with a real host owner and typed shutdown.

use ng_gateway_native::budget::HostBudgetProvider;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::ffi::{
    abi::{
        NgByteSlice, NgFactoryBootstrap, NgFactoryResult, NG_STATUS_INVALID_BUFFER,
        NG_STATUS_NATIVE_IO, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
    },
    factory,
    runtime::LibraryRuntime,
};
use std::{
    cell::Cell,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    ptr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

struct Payload {
    host: ByteBudget,
    dropped_with_credit: Arc<AtomicUsize>,
}

impl Drop for Payload {
    fn drop(&mut self) {
        self.dropped_with_credit
            .store(self.host.used_bytes(), Ordering::Release);
    }
}

fn output() -> NgFactoryResult {
    NgFactoryResult {
        handle: ptr::null_mut(),
        os_error: 0,
        reserved: 0,
    }
}

#[test]
fn factory_refuses_then_releases() -> StdResult<()> {
    let original = ByteBudget::try_new(16 * 1024)?;
    let root = original.used_bytes();
    let provider = HostBudgetProvider::new(&original)?;
    let foreign = HostBudgetProvider::new(&original)?;
    let baseline = original.used_bytes();
    let runtime = LibraryRuntime::new();
    let mut result = output();
    let construction = Cell::new(0);
    let dropped = Arc::new(AtomicUsize::new(0));
    let make = |_, _| {
        construction.set(construction.get() + 1);
        Ok(Payload {
            host: original.clone(),
            dropped_with_credit: Arc::clone(&dropped),
        })
    };
    let invoke = |boot, output: &mut _| {
        // SAFETY: Both test providers and the exclusive result outlive this call.
        unsafe { factory::create(&runtime, boot, output, "factory-ownership", make) }
    };
    let boot = |provider: &HostBudgetProvider, worker_threads, flags| NgFactoryBootstrap {
        installation_root: NgByteSlice {
            data: b"/".as_ptr(),
            len: 1,
        },
        budget: provider.callbacks(),
        model_budget: provider.callbacks(),
        worker_threads,
        max_blocking_threads: 1,
        reserved: 0,
        flags,
    };
    let pressure = original
        .reserve(original.limit() - baseline)
        .ok_or(StdErrorKind::OutOfMemory)?;
    assert_eq!(
        invoke(boot(&provider, 1, 0), &mut result),
        NG_STATUS_RESOURCE_LIMIT
    );
    assert_eq!(
        invoke(boot(&provider, 0, 0), &mut result),
        NG_STATUS_INVALID_BUFFER
    );
    assert!(result.handle.is_null());
    assert_eq!(construction.get(), 0);
    assert_eq!(original.used_bytes(), original.limit());
    drop(pressure);

    let mut missing_models = boot(&provider, 1, 0);
    missing_models.model_budget.retain_context = None;
    assert_eq!(
        invoke(missing_models, &mut result),
        NG_STATUS_INVALID_BUFFER
    );
    assert!(result.handle.is_null());
    assert_eq!(construction.get(), 0);
    assert_eq!(original.used_bytes(), baseline);

    let mut relative = boot(&provider, 1, 0);
    relative.installation_root = NgByteSlice {
        data: b"local".as_ptr(),
        len: 5,
    };
    assert_eq!(invoke(relative, &mut result), NG_STATUS_INVALID_BUFFER);
    assert!(result.handle.is_null());
    assert_eq!(original.used_bytes(), baseline);
    assert_eq!(invoke(boot(&provider, 1, 0), &mut result), NG_STATUS_OK);
    let owned = result.handle;
    assert!(!owned.is_null());
    let active = original.used_bytes();
    assert!(active > baseline);
    assert_eq!(
        invoke(boot(&foreign, 1, 0), &mut result),
        NG_STATUS_INVALID_BUFFER
    );
    assert_eq!(
        invoke(boot(&provider, 2, 0), &mut result),
        NG_STATUS_INVALID_BUFFER
    );
    let mut other_installation = boot(&provider, 1, 0);
    other_installation.installation_root = NgByteSlice {
        data: b"/another-installation".as_ptr(),
        len: b"/another-installation".len() as u64,
    };
    assert_eq!(
        invoke(other_installation, &mut result),
        NG_STATUS_INVALID_BUFFER
    );
    assert!(result.handle.is_null());
    assert_eq!(construction.get(), 1);
    assert_eq!(original.used_bytes(), active);

    drop(foreign);
    drop(provider);
    let before_release = original.used_bytes();
    assert!(before_release > root);
    // SAFETY: The result is the one outstanding test payload and no borrower remains.
    assert_eq!(unsafe { factory::release::<Payload>(owned) }, NG_STATUS_OK);
    assert_eq!(dropped.load(Ordering::Acquire), before_release);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

#[test]
fn factory_preserves_native_errno() -> StdResult<()> {
    let original = ByteBudget::try_new(16 * 1024)?;
    let provider = HostBudgetProvider::new(&original)?;
    let baseline = original.used_bytes();
    let runtime = LibraryRuntime::new();
    let mut result = output();
    // SAFETY: The host owns the actual budget and synchronous output slot.
    let code = unsafe {
        factory::create::<()>(
            &runtime,
            NgFactoryBootstrap {
                installation_root: NgByteSlice {
                    data: b"/".as_ptr(),
                    len: 1,
                },
                max_blocking_threads: 1,
                reserved: 0,
                budget: provider.callbacks(),
                model_budget: provider.callbacks(),
                worker_threads: 1,
                flags: 0,
            },
            &mut result,
            "factory-native-error",
            |_, _| Err(IoError::from_raw_os_error(5)),
        )
    };
    assert_eq!(code, NG_STATUS_NATIVE_IO);
    assert_eq!(result.os_error, 5);
    assert!(result.handle.is_null());
    assert!(provider.drained());
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
