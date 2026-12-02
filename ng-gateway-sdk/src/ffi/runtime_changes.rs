//! Native subscriptions to scoped host topology and authorization changes.

use super::{
    abi::{
        NgHostRuntimeChanges, NgOperationHandle, NgOperationKey, NgOperationOutcome,
        NgOperationReceiver, NgPointIds, NgRuntimeNotice, NgRuntimeSink, NgRuntimeSubscribe,
        NG_POINT_CHANGE_BATCH, NG_POINT_CHANGE_RESCAN, NG_SCOPE_ALL, NG_SCOPE_APP,
        NG_STATUS_CANCELLED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
        NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED, NG_SUBSCRIBE_POINTS,
        NG_SUBSCRIBE_SCOPE,
    },
    lease::Endpoint,
    operation::Retained,
};
use crate::{
    admission::ByteBudget,
    allocation::Shared,
    northward::runtime_api::{PointChange, ScopeChange},
};

use maitake_sync::{blocking::Mutex, spin::Spinlock, WaitQueue};
use std::{
    ffi::c_void,
    num::NonZeroU64,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::{self, NonNull},
    slice,
};

type Cancel = unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32;
type Release = unsafe extern "C" fn(NgOperationHandle) -> u32;

/// One change from the host's installed runtime.
pub trait NativeNotice: Sized + Send + Sync + 'static {
    /// The versioned subscription selector.
    const SUBSCRIPTION: u32;

    /// Copy the fields needed after this synchronous notice.
    ///
    /// # Safety
    /// The issuing host keeps the complete immutable arrays live through this callback.
    unsafe fn copy_notice(payload: NgRuntimeNotice, original: &ByteBudget) -> Result<Self, u32>;

    /// Combine pending hints when the consumer is behind.
    fn coalesce(self, next: Self) -> Self;
}

impl NativeNotice for ScopeChange {
    const SUBSCRIPTION: u32 = NG_SUBSCRIBE_SCOPE;

    unsafe fn copy_notice(payload: NgRuntimeNotice, _: &ByteBudget) -> Result<Self, u32> {
        if !hint_only(&payload) {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        match (payload.kind, payload.app_id) {
            (NG_SCOPE_APP, id) if id > 0 => Ok(Self::App(id)),
            (NG_SCOPE_ALL, 0) => Ok(Self::All),
            _ => Err(NG_STATUS_INVALID_BUFFER),
        }
    }

    fn coalesce(self, next: Self) -> Self {
        if self == next {
            self
        } else {
            Self::All
        }
    }
}

impl NativeNotice for PointChange {
    const SUBSCRIPTION: u32 = NG_SUBSCRIBE_POINTS;

    unsafe fn copy_notice(payload: NgRuntimeNotice, original: &ByteBudget) -> Result<Self, u32> {
        if payload.kind == NG_POINT_CHANGE_RESCAN && payload.app_id == 0 && hint_only(&payload) {
            return Ok(Self::Rescan);
        }
        if payload.app_id != 0 || payload.device_id <= 0 || payload.kind != NG_POINT_CHANGE_BATCH {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let copied = (|| {
            // SAFETY: The provider lends all three contiguous arrays through this call.
            let [added, updated, removed] = unsafe {
                [
                    copy_ids(payload.added, original)?,
                    copy_ids(payload.updated, original)?,
                    copy_ids(payload.removed, original)?,
                ]
            };
            Ok(Self::Batch {
                device_id: payload.device_id,
                added,
                updated,
                removed,
            })
        })();
        match copied {
            Err(NG_STATUS_RESOURCE_LIMIT) => Ok(Self::Rescan),
            result => result,
        }
    }

    fn coalesce(self, _: Self) -> Self {
        Self::Rescan
    }
}

fn hint_only(payload: &NgRuntimeNotice) -> bool {
    payload.device_id == 0
        && payload.added.is_absent()
        && payload.updated.is_absent()
        && payload.removed.is_absent()
}

unsafe fn copy_ids(slice: NgPointIds, original: &ByteBudget) -> Result<Option<Shared<[i32]>>, u32> {
    let length = usize::try_from(slice.len).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    if length == 0 {
        return Ok(None);
    }
    let bytes = length
        .checked_mul(size_of::<i32>())
        .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
    if bytes > isize::MAX as usize || slice.data.is_null() || !slice.data.is_aligned() {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    if bytes > original.limit() {
        return Err(NG_STATUS_RESOURCE_LIMIT);
    }
    // SAFETY: The original provider lends this full immutable span during the callback.
    let ids = unsafe { slice::from_raw_parts(slice.data, length) };
    Shared::try_from_slice(original, ids)
        .map(Some)
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)
}

struct State<T> {
    pending: Option<T>,
    terminal: Option<u32>,
    active: bool,
}

struct Inbox<T> {
    key: NgOperationKey,
    original: ByteBudget,
    state: Mutex<State<T>, Spinlock>,
    changed: WaitQueue<Spinlock>,
}

/// One remote subscription. Pending notices coalesce into a live scope rescan.
pub struct NativeRuntimeChanges<T: NativeNotice> {
    handle: NonNull<c_void>,
    inbox: Endpoint<Inbox<T>>,
    _provider: Retained,
    cancel: Cancel,
    release: Release,
}

// SAFETY: The issuing host owns the opaque address and supports dispatch on any worker.
unsafe impl<T: NativeNotice> Send for NativeRuntimeChanges<T> {}
// SAFETY: Shared readers only observe the retained local inbox and cannot retire the handle.
unsafe impl<T: NativeNotice> Sync for NativeRuntimeChanges<T> {}

impl<T: NativeNotice> NativeRuntimeChanges<T> {
    /// Subscribe to the bound application's scope or point changes.
    ///
    /// # Safety
    /// The host supplies its canonical thread-safe context and keeps it published through retain.
    pub unsafe fn subscribe(
        raw: NgHostRuntimeChanges,
        original: &ByteBudget,
        operation: NonZeroU64,
    ) -> Result<Self, u32> {
        let (Some(subscribe), Some(cancel), Some(release)) =
            (raw.subscribe, raw.cancel, raw.release)
        else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        if raw.generation == 0 {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        // SAFETY: The caller keeps the installed provider alive through the initial retain.
        let provider = unsafe { Retained::open(raw.owner) }?;
        let key = NgOperationKey {
            id: operation.get(),
            generation: raw.generation,
        };
        let inbox = Endpoint::new(original, || Inbox {
            key,
            original: original.clone(),
            state: Mutex::new_with_raw_mutex(
                State {
                    pending: None,
                    terminal: None,
                    active: true,
                },
                Spinlock::new(),
            ),
            changed: WaitQueue::new_with_raw_mutex(Spinlock::new()),
        })
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        let owner = inbox.callbacks();
        let request = NgRuntimeSubscribe {
            key,
            changes: NgRuntimeSink {
                owner,
                deliver: Some(deliver::<T>),
            },
            terminal: NgOperationReceiver {
                owner,
                finish: Some(terminal::<T>),
            },
            kind: T::SUBSCRIPTION,
            reserved: 0,
        };
        let mut output = ptr::null_mut();
        // SAFETY: These original contexts and the exclusive output are live during dispatch.
        let status = unsafe { subscribe(provider.context(), request, &mut output) };
        inbox.close();
        match (status, NonNull::new(output)) {
            (NG_STATUS_OK, Some(handle)) => Ok(Self {
                handle,
                inbox,
                _provider: provider,
                cancel,
                release,
            }),
            (code, None) if code != NG_STATUS_OK => Err(code),
            _ => Err(NG_STATUS_INVALID_BUFFER),
        }
    }

    /// Observe the next current-scope hint or the original subscription's terminal end.
    pub async fn next(&self) -> Result<Option<T>, u32> {
        let inbox = self.inbox.value();
        loop {
            let changed = inbox.changed.wait();
            {
                let mut state = inbox.state.lock();
                if let Some(notice) = state.pending.take() {
                    return Ok(Some(notice));
                }
                if let Some(status) = state.terminal {
                    return match status {
                        NG_STATUS_OK | NG_STATUS_CANCELLED => Ok(None),
                        code => Err(code),
                    };
                }
            }
            let _ = changed.await;
        }
    }
}

impl<T: NativeNotice> Drop for NativeRuntimeChanges<T> {
    fn drop(&mut self) {
        let inbox = self.inbox.value();
        let active = {
            let mut state = inbox.state.lock();
            state.active = false;
            state.terminal.is_none()
        };
        if active {
            // SAFETY: This unique owner cancels its still-live original generation.
            let _ = unsafe { (self.cancel)(self.handle.as_ptr(), inbox.key) };
        }
        // SAFETY: The original host retires its own opaque handle.
        let status = unsafe { (self.release)(self.handle.as_ptr()) };
        if status != NG_STATUS_OK {
            tracing::error!(status, "host scope subscription release was refused");
        }
    }
}

unsafe extern "C" fn deliver<T: NativeNotice>(
    context: *mut c_void,
    payload: NgRuntimeNotice,
) -> u32 {
    // SAFETY: The native host retains the exact receiving inbox through the whole callback.
    let Some(inbox) = (unsafe { Endpoint::<Inbox<T>>::retained(context) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if payload.reserved != 0 {
        return NG_STATUS_INVALID_BUFFER;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut state = inbox.state.lock();
        if !state.active || state.terminal.is_some() {
            return Err(NG_STATUS_RESOURCE_RETIRED);
        }
        // SAFETY: This retained peer borrows the original payload through this callback.
        let event = unsafe { T::copy_notice(payload, &inbox.original) }?;
        state.pending = Some(match state.pending.take() {
            None => event,
            Some(previous) => previous.coalesce(event),
        });
        Ok(())
    }));
    match result {
        Ok(Ok(())) => {
            let _ = catch_unwind(AssertUnwindSafe(|| inbox.changed.wake_all()));
            NG_STATUS_OK
        }
        Ok(Err(code)) => code,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

unsafe extern "C" fn terminal<T: NativeNotice>(
    context: *mut c_void,
    key: NgOperationKey,
    reply: NgOperationOutcome,
) -> u32 {
    // SAFETY: The worker retains the original receiving inbox through its terminal callback.
    let Some(inbox) = (unsafe { Endpoint::<Inbox<T>>::retained(context) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    {
        let mut state = inbox.state.lock();
        if key != inbox.key || !state.active || state.terminal.is_some() {
            return NG_STATUS_RESOURCE_RETIRED;
        }
        if reply.reserved != 0
            || !reply.object.is_absent()
            || reply.bytes.len != 0
            || !reply.bytes.data.is_null()
        {
            state.terminal = Some(NG_STATUS_INVALID_BUFFER);
        } else {
            state.terminal = Some(reply.status);
        }
    }
    let _ = catch_unwind(AssertUnwindSafe(|| inbox.changed.wake_all()));
    NG_STATUS_OK
}
