use super::*;
use crate::{ffi::owned::Prepared, northward::PluginConfig};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{runtime::Builder, sync::oneshot, task, time};

#[derive(Default)]
struct Host {
    live: AtomicUsize,
    finishes: AtomicUsize,
    status: AtomicU32,
    retired: AtomicBool,
}

unsafe extern "C" fn retain(context: *mut c_void) -> u32 {
    // SAFETY: The test keeps the original dispatch owner live until the worker exits.
    let host = unsafe { &*context.cast::<Host>() };
    if host.retired.load(Ordering::Acquire) {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    host.live.fetch_add(1, Ordering::AcqRel);
    NG_STATUS_OK
}

unsafe extern "C" fn release_host(context: *mut c_void) -> u32 {
    // SAFETY: The test keeps this same host context until every native use ends.
    let host = unsafe { &*context.cast::<Host>() };
    host.live.fetch_sub(1, Ordering::AcqRel);
    NG_STATUS_OK
}

unsafe extern "C" fn terminal(
    context: *mut c_void,
    _: NgOperationKey,
    result: NgOperationOutcome,
) -> u32 {
    // SAFETY: One native receipt still retains the original test owner.
    let host = unsafe { &*context.cast::<Host>() };
    host.status.store(result.status, Ordering::Release);
    host.finishes.fetch_add(1, Ordering::AcqRel);
    if host.retired.load(Ordering::Acquire) {
        NG_STATUS_RESOURCE_RETIRED
    } else {
        NG_STATUS_OK
    }
}

const KEY: NgOperationKey = NgOperationKey {
    id: (1 << 53) + 11,
    generation: u64::MAX,
};

fn request(input: &Host, receiver: &Host) -> NgOperationRequest {
    let retained = |host: &Host| NgRetainedContext {
        context: ptr::from_ref(host).cast_mut().cast(),
        retain: Some(retain),
        release: Some(release_host),
    };
    NgOperationRequest {
        key: KEY,
        input: NgOperationInput {
            owner: retained(input),
            bytes: NgByteSlice::from_static(b"native operation payload"),
            objects: [NgNativeObject::absent(); 2],
        },
        receiver: NgOperationReceiver {
            owner: retained(receiver),
            finish: Some(terminal),
        },
        operation: 1,
        reserved: 0,
    }
}

#[test]
fn cancellation_keeps_original_generation() -> StdResult<()> {
    let original = ByteBudget::try_new(16 * 1024)?;
    let baseline = original.used_bytes();
    let input = Host::default();
    let receiver = Host::default();
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let called = Arc::new(AtomicBool::new(false));
    let observe = Arc::clone(&called);
    let mut handle = ptr::null_mut();
    // SAFETY: Both original contexts and the output remain live through this call.
    let code = unsafe {
        start(
            runtime.handle(),
            &original,
            request(&input, &receiver),
            &mut handle,
            AcknowledgementMode::Direct,
            move |_, _| async move {
                observe.store(true, Ordering::Release);
                Reply::status(NG_STATUS_OK)
            },
        )
    };
    assert_eq!(code, NG_STATUS_OK);
    let stale = NgOperationKey {
        generation: KEY.generation - 1,
        ..KEY
    };
    // SAFETY: The original issued handle is not released while either call borrows it.
    assert_eq!(unsafe { cancel(handle, stale) }, NG_STATUS_RESOURCE_RETIRED);
    // SAFETY: The fixture retains this operation handle until cancellation has returned.
    assert_eq!(unsafe { cancel(handle, KEY) }, NG_STATUS_OK);
    runtime.block_on(async { task::yield_now().await });
    assert!(!called.load(Ordering::Acquire));
    assert_eq!(receiver.status.load(Ordering::Acquire), NG_STATUS_CANCELLED);
    assert_eq!(receiver.finishes.load(Ordering::Acquire), 1);
    assert_eq!(input.live.load(Ordering::Acquire), 0);
    assert_eq!(receiver.live.load(Ordering::Acquire), 0);
    // SAFETY: This consumes the sole test handle after all synchronous borrows.
    assert_eq!(unsafe { release(handle) }, NG_STATUS_OK);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[test]
fn released_handle_preserves_input_until_terminal() -> StdResult<()> {
    let original = ByteBudget::try_new(16 * 1024)?;
    let baseline = original.used_bytes();
    let input = Host::default();
    let receiver = Host::default();
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let (started, observed) = oneshot::channel();
    let (finish, work) = oneshot::channel();
    let mut handle = ptr::null_mut();
    // SAFETY: Both test contexts outlive the accepted work and the output is exclusive.
    let code = unsafe {
        start(
            runtime.handle(),
            &original,
            request(&input, &receiver),
            &mut handle,
            AcknowledgementMode::Direct,
            move |input, _| async move {
                if started.send(()).is_err() || work.await.is_err() {
                    return Reply::status(NG_STATUS_PLUGIN_FAILURE);
                }
                let status = if input.bytes() == b"native operation payload" {
                    NG_STATUS_OK
                } else {
                    NG_STATUS_INVALID_BUFFER
                };
                Reply::status(status)
            },
        )
    };
    assert_eq!(code, NG_STATUS_OK);
    runtime.block_on(observed).map_err(IoError::other)?;
    assert_eq!(input.live.load(Ordering::Acquire), 1);
    assert_eq!(receiver.live.load(Ordering::Acquire), 1);
    assert_eq!(receiver.finishes.load(Ordering::Acquire), 0);
    // SAFETY: This retires only the sole caller handle while the task retains its own input.
    assert_eq!(unsafe { release(handle) }, NG_STATUS_OK);
    assert!(original.used_bytes() > baseline);
    finish
        .send(())
        .map_err(|()| IoError::other("worker left before terminal"))?;
    runtime.block_on(async {
        time::timeout(Duration::from_secs(5), async {
            while receiver.live.load(Ordering::Acquire) != 0 {
                task::yield_now().await;
            }
        })
        .await
    })?;
    assert_eq!(input.live.load(Ordering::Acquire), 0);
    assert_eq!(receiver.status.load(Ordering::Acquire), NG_STATUS_OK);
    assert_eq!(receiver.finishes.load(Ordering::Acquire), 1);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[test]
fn refused_dispatch_retires_partial_retention() -> StdResult<()> {
    let original = ByteBudget::try_new(16 * 1024)?;
    let baseline = original.used_bytes();
    let input = Host::default();
    let receiver = Host::default();
    let runtime = Builder::new_current_thread().build()?;
    let submit = |output: &mut _| {
        // SAFETY: The dispatcher borrows the test owners for this exclusive call.
        unsafe {
            start(
                runtime.handle(),
                &original,
                request(&input, &receiver),
                output,
                AcknowledgementMode::Direct,
                |_, _| async { Reply::status(NG_STATUS_OK) },
            )
        }
    };
    let pressure = original
        .reserve(original.limit() - baseline)
        .ok_or(StdErrorKind::OutOfMemory)?;
    let mut handle = ptr::null_mut();
    assert_eq!(submit(&mut handle), NG_STATUS_RESOURCE_LIMIT);
    assert!(handle.is_null());
    assert_eq!(input.live.load(Ordering::Acquire), 0);
    assert_eq!(receiver.live.load(Ordering::Acquire), 0);
    drop(pressure);

    receiver.retired.store(true, Ordering::Release);
    assert_eq!(submit(&mut handle), NG_STATUS_RESOURCE_RETIRED);
    assert!(handle.is_null());
    assert_eq!(input.live.load(Ordering::Acquire), 0);
    assert_eq!(receiver.live.load(Ordering::Acquire), 0);
    assert_eq!(receiver.finishes.load(Ordering::Acquire), 0);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[derive(Debug)]
struct ObservedConfig(Arc<AtomicUsize>);

impl PluginConfig for ObservedConfig {}

impl Drop for ObservedConfig {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

#[test]
fn refused_result_releases_original_object() -> StdResult<()> {
    let original = ByteBudget::try_new(16 * 1024)?;
    let baseline = original.used_bytes();
    let input = Host::default();
    let receiver = Host::default();
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let dropped = Arc::new(AtomicUsize::new(0));
    let observe = Arc::clone(&dropped);
    let budget = original.clone();
    let mut handle = ptr::null_mut();
    // SAFETY: The test keeps both original contexts alive through the full worker lifetime.
    let code = unsafe {
        start(
            runtime.handle(),
            &original,
            request(&input, &receiver),
            &mut handle,
            AcknowledgementMode::Direct,
            move |_, _| async move {
                match Prepared::new(&budget) {
                    Ok(storage) => Reply::offered(OfferedObject::plugin(
                        storage,
                        Arc::new(ObservedConfig(observe)),
                    )),
                    Err(_) => Reply::status(NG_STATUS_RESOURCE_LIMIT),
                }
            },
        )
    };
    assert_eq!(code, NG_STATUS_OK);
    receiver.retired.store(true, Ordering::Release);
    runtime.block_on(async { task::yield_now().await });
    assert_eq!(receiver.status.load(Ordering::Acquire), NG_STATUS_OK);
    assert_eq!(receiver.finishes.load(Ordering::Acquire), 1);
    assert_eq!(dropped.load(Ordering::Acquire), 1);
    assert_eq!(receiver.live.load(Ordering::Acquire), 0);
    // SAFETY: This consumes the sole live handle of this completed request.
    assert_eq!(unsafe { release(handle) }, NG_STATUS_OK);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
