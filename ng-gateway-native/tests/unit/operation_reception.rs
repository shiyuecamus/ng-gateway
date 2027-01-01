//! Native receiver retirement with isolated test callbacks and real image ownership.

use super::{FactoryError, NativeOperation, OperationCallbacks, OperationInput, ResidentImage};
use crate::{
    capability_invoke::CapabilityCallbacks, plugin_identity::resident::NativeImageRegistry,
};
use bytes::Bytes;
use ng_gateway_domain::{
    domain::native_artifact::NativeImageLimits, lifecycle::installation::RuntimePaths,
};
use ng_gateway_runtime::{admission::ByteBudget, execution::ProcessMemory};
use ng_gateway_sdk::{
    ffi::abi::{
        NgByteSlice, NgCapabilityInvokeRequest, NgNativeObject, NgOperationHandle, NgOperationKey,
        NgOperationOutcome, NgOperationReceiver, NgRetainedContext, NG_PLUGIN_SOUTHWARD,
        NG_STATUS_CANCELLED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED,
    },
    sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
};
use ng_gateway_test_support::{identity::IdentityFixture, native_budget};
use std::{
    env,
    error::Error,
    future::Future,
    ptr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Barrier,
    },
    task::{Context, Wake, Waker},
    thread,
    time::Duration,
};
use tokio::{process::Command, time};

/// Give the original image policy one independent process per test case.
async fn run_in_fresh_process(name: &str) -> Result<bool, Box<dyn Error>> {
    const CASE_ENV: &str = "NG_TEST_NATIVE_RECEPTION_CASE";
    let selector = format!("operation::reception_cases::{name}");
    if env::var(CASE_ENV).ok().as_deref() == Some(selector.as_str()) {
        return Ok(false);
    }
    let temporary = tempfile::tempdir()?;
    let mut child = Command::new(env::current_exe()?);
    child
        .args([
            selector.as_str(),
            "--exact",
            "--test-threads=1",
            "--format=pretty",
        ])
        .env(CASE_ENV, &selector)
        .env("TMPDIR", temporary.path())
        .env("TMP", temporary.path())
        .env("TEMP", temporary.path())
        .kill_on_drop(true);
    let output = time::timeout(Duration::from_secs(30), child.output()).await??;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let passed = format!("test {selector} ... ok");
    if !output.status.success()
        || stdout
            .lines()
            .filter(|line| *line == "running 1 test")
            .count()
            != 1
        || stdout.lines().filter(|line| *line == passed).count() != 1
    {
        return Err(format!(
            "Isolated native test {selector} did not run successfully: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(true)
}

/// Count the host outcome notification delivered to the registered waiter.
#[derive(Default)]
struct WakeCount(AtomicUsize);

impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Calls {
    cancelled: AtomicUsize,
    released: AtomicUsize,
}

struct IssuedOperation {
    key: NgOperationKey,
    calls: Arc<Calls>,
}

extern "C" fn cancel_fixture(handle: NgOperationHandle, key: NgOperationKey) -> u32 {
    // SAFETY: Dispatch issued this exact boxed state and cancel borrows it before unique release.
    let Some(state) = (unsafe { handle.cast::<IssuedOperation>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if state.key != key {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    state.calls.cancelled.fetch_add(1, Ordering::SeqCst);
    NG_STATUS_OK
}

extern "C" fn release_fixture(handle: NgOperationHandle) -> u32 {
    if handle.is_null() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The fixture dispatch transferred this exact Box and the host releases it once.
    let state = unsafe { Box::from_raw(handle.cast::<IssuedOperation>()) };
    state.calls.released.fetch_add(1, Ordering::SeqCst);
    NG_STATUS_OK
}

extern "C" fn no_object(_: NgNativeObject) -> u32 {
    NG_STATUS_INVALID_BUFFER
}

extern "C" fn no_invoke(
    _: NgNativeObject,
    _: NgCapabilityInvokeRequest,
    _: *mut NgOperationHandle,
) -> u32 {
    NG_STATUS_INVALID_BUFFER
}

extern "C" fn no_body(_: NgNativeObject, _: *mut NgByteSlice) -> u32 {
    NG_STATUS_INVALID_BUFFER
}

fn fixture_callbacks() -> OperationCallbacks {
    OperationCallbacks {
        start: None,
        cancel: cancel_fixture,
        release: release_fixture,
        release_object: no_object,
        create_northward: None,
        create_southward: None,
        run_southward: None,
        southward_schedule: None,
        southward_session_capabilities: None,
        collection: None,
        control_binding: None,
        start_control: None,
        capability: CapabilityCallbacks {
            invoke: no_invoke,
            body: no_body,
        },
        material: None,
        commissioning: None,
        run_northward: None,
    }
}

struct HostReference(NgRetainedContext);

impl HostReference {
    /// Retain a valid context while the producer is still inside dispatch.
    fn retain(owner: NgRetainedContext) -> Result<Self, u32> {
        let retain = owner.retain.ok_or(NG_STATUS_INVALID_BUFFER)?;
        // SAFETY: The operation request lent this currently published original host context.
        let status = unsafe { retain(owner.context) };
        if status == NG_STATUS_OK {
            Ok(Self(owner))
        } else {
            Err(status)
        }
    }

    /// Complete an ordinary cancellation while this original receipt reference is live.
    fn cancelled(&self, receiver: &NgOperationReceiver, key: NgOperationKey) -> u32 {
        if self.0.context != receiver.owner.context {
            return NG_STATUS_INVALID_BUFFER;
        }
        let Some(finish) = receiver.finish else {
            return NG_STATUS_INVALID_BUFFER;
        };
        let result = NgOperationOutcome {
            status: NG_STATUS_CANCELLED,
            reserved: 0,
            bytes: NgByteSlice {
                data: ptr::null(),
                len: 0,
            },
            object: NgNativeObject::absent(),
        };
        // SAFETY: This guard still owns one original reference. The callback borrows an empty result.
        unsafe { finish(self.0.context, key, result) }
    }
}

impl Drop for HostReference {
    fn drop(&mut self) {
        if let Some(release) = self.0.release {
            // SAFETY: This unique guard retires the context reference acquired from the host.
            let status = unsafe { release(self.0.context) };
            assert_eq!(status, NG_STATUS_OK);
        }
    }
}

async fn actual_image() -> Result<Arc<ResidentImage>, Box<dyn Error>> {
    let fixture = IdentityFixture::compile(
        NG_PLUGIN_SOUTHWARD,
        false,
        SDK_BOOT_CONTRACT,
        SDK_VERSION,
        Some(SDK_BUILD_ID),
        None,
    )?;
    let registry = NativeImageRegistry::process(
        NativeImageLimits {
            max_images: 1,
            max_total_bytes: 16 * 1024 * 1024,
            max_image_bytes: 16 * 1024 * 1024,
            max_concurrent_loads: 1,
        },
        &ProcessMemory::from(native_budget::original()),
        Default::default(),
        &RuntimePaths::capture(".").expect("absolute test installation root"),
    )?;
    Ok(registry.with_image(fixture.path(), None, Ok).await?)
}

struct PendingFixture {
    operation: NativeOperation,
    calls: Arc<Calls>,
    owner: HostReference,
    receiver: HostReference,
    callback: NgOperationReceiver,
}

impl PendingFixture {
    /// Dispatch a valid host operation and retain the producer's two original references.
    fn start(
        image: Arc<ResidentImage>,
        original: &ByteBudget,
        key: NgOperationKey,
    ) -> Result<Self, Box<dyn Error>> {
        let calls = Arc::new(Calls::default());
        let mut retained = None;
        let operation = NativeOperation::dispatch(
            image,
            fixture_callbacks(),
            original,
            key,
            OperationInput::Convert {
                bytes: Bytes::new(),
            },
            |_, request, output| {
                let owner = match HostReference::retain(request.input.owner) {
                    Ok(value) => value,
                    Err(status) => return status,
                };
                let receiver = match HostReference::retain(request.receiver.owner) {
                    Ok(value) => value,
                    Err(status) => return status,
                };
                retained = Some((owner, receiver, request.receiver));
                let handle = Box::new(IssuedOperation {
                    key,
                    calls: Arc::clone(&calls),
                });
                // SAFETY: Dispatch lends this real output location and accepts unique operation ownership.
                unsafe { output.write(Box::into_raw(handle).cast()) };
                NG_STATUS_OK
            },
        )?;
        let (owner, receiver, callback) =
            retained.ok_or("accepted operation lost its original references")?;
        Ok(Self {
            operation,
            calls,
            owner,
            receiver,
            callback,
        })
    }
}

#[tokio::test]
async fn reception_requires_both_releases() -> Result<(), Box<dyn Error>> {
    if run_in_fresh_process("reception_requires_both_releases").await? {
        return Ok(());
    }
    let original = ByteBudget::try_new(1024 * 1024)?;
    let baseline = original.used_bytes();
    let key = NgOperationKey {
        id: 7,
        generation: 5,
    };
    let stale = NgOperationKey {
        generation: 4,
        ..key
    };
    let PendingFixture {
        operation,
        calls,
        owner,
        receiver,
        callback,
    } = PendingFixture::start(actual_image().await?, &original, key)?;
    let operation = Arc::new(operation);
    let barrier = Barrier::new(2);
    thread::scope(|scope| {
        let moved = Arc::clone(&operation);
        let peer = &barrier;
        scope.spawn(move || {
            peer.wait();
            assert!(matches!(
                moved.cancel(stale),
                Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
            ));
        });
        barrier.wait();
        assert!(matches!(
            operation.cancel(stale),
            Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
        ));
    });
    assert_eq!(
        receiver.cancelled(&callback, stale),
        NG_STATUS_RESOURCE_RETIRED
    );
    assert_eq!(receiver.cancelled(&callback, key), NG_STATUS_OK);
    assert_eq!(
        receiver.cancelled(&callback, key),
        NG_STATUS_RESOURCE_RETIRED
    );
    assert!(matches!(
        HostReference::retain(callback.owner),
        Err(NG_STATUS_RESOURCE_RETIRED)
    ));
    let mut outcome = Box::pin(operation.outcome());
    let wakes = Arc::new(WakeCount::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut task = Context::from_waker(&waker);
    assert!(outcome.as_mut().poll(&mut task).is_pending());
    drop(owner);
    assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
    assert!(outcome.as_mut().poll(&mut task).is_pending());
    assert!(original.used_bytes() > baseline);
    drop(receiver);
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    let done = time::timeout(Duration::from_secs(1), &mut outcome).await?;
    assert_eq!(done.status, NG_STATUS_CANCELLED);
    assert!(done.object.is_none());
    drop(outcome);
    drop(operation);
    assert_eq!(calls.cancelled.load(Ordering::SeqCst), 0);
    assert_eq!(calls.released.load(Ordering::SeqCst), 1);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn drop_fences_retained_completion() -> Result<(), Box<dyn Error>> {
    if run_in_fresh_process("drop_fences_retained_completion").await? {
        return Ok(());
    }
    let original = ByteBudget::try_new(1024 * 1024)?;
    let baseline = original.used_bytes();
    let key = NgOperationKey {
        id: 9,
        generation: 3,
    };
    let PendingFixture {
        operation,
        calls,
        owner,
        receiver,
        callback,
    } = PendingFixture::start(actual_image().await?, &original, key)?;
    thread::scope(|scope| {
        scope.spawn(move || drop(operation));
    });
    assert_eq!(calls.cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(calls.released.load(Ordering::SeqCst), 1);
    assert!(original.used_bytes() > baseline);
    assert_eq!(
        receiver.cancelled(&callback, key),
        NG_STATUS_RESOURCE_RETIRED
    );
    drop(owner);
    assert!(original.used_bytes() > baseline);
    drop(receiver);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn refused_dispatch_returns_reference() -> Result<(), Box<dyn Error>> {
    if run_in_fresh_process("refused_dispatch_returns_reference").await? {
        return Ok(());
    }
    let original = ByteBudget::try_new(1024 * 1024)?;
    let baseline = original.used_bytes();
    let key = NgOperationKey {
        id: 11,
        generation: 2,
    };
    let mut acquired = false;
    let refused = NativeOperation::dispatch(
        actual_image().await?,
        fixture_callbacks(),
        &original,
        key,
        OperationInput::Convert {
            bytes: Bytes::new(),
        },
        |_, request, _| {
            let owner = match HostReference::retain(request.input.owner) {
                Ok(value) => value,
                Err(status) => return status,
            };
            acquired = true;
            // The producer withdraws admission before issuing an operation handle.
            drop(owner);
            NG_STATUS_RESOURCE_LIMIT
        },
    );
    assert!(acquired, "the original input reference was never acquired");
    assert!(matches!(
        refused,
        Err(FactoryError::Status(NG_STATUS_RESOURCE_LIMIT))
    ));
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
