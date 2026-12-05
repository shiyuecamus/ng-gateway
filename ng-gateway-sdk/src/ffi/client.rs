//! Original request and terminal receipt ownership for C-backed host calls.

use super::{
    abi::{
        NgByteSlice, NgNativeObject, NgOperationHandle, NgOperationInput, NgOperationKey,
        NgOperationOutcome, NgOperationReceiver, NgOperationRequest, NG_STATUS_INVALID_BUFFER,
        NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED,
    },
    lease::Endpoint,
};
use crate::{admission::ByteBudget, allocation::Shared};
use bytes::Bytes;
use maitake_sync::{blocking::Mutex, spin::Spinlock, WaitQueue};
use std::{
    ffi::c_void,
    mem,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::{self, NonNull},
    slice,
};

pub(super) type Signal = unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32;
pub(super) type Release = unsafe extern "C" fn(NgOperationHandle) -> u32;
pub(super) type ReleaseObject = unsafe extern "C" fn(NgNativeObject) -> u32;

#[derive(Clone, Copy)]
pub(super) enum Expectation {
    Payload,
    Object { kind: u32, release: ReleaseObject },
}

enum Received {
    Payload(Option<Shared<[u8]>>),
    Object(HostObject),
}

type Outcome = Result<Received, u32>;

#[derive(Clone, Copy)]
pub(super) struct Controls {
    pub(super) cancel: Signal,
    pub(super) release: Release,
}

struct Receipt {
    key: NgOperationKey,
    bytes: Bytes,
    original: ByteBudget,
    expected: Expectation,
    reply: Mutex<Reception, Spinlock>,
    changed: WaitQueue<Spinlock>,
}

struct Reception {
    open: bool,
    outcome: Option<Outcome>,
}

/// A sole original handle and the receiving context it can still reach.
pub(super) struct Call {
    controls: Controls,
    receipt: Endpoint<Receipt>,
    handle: NonNull<c_void>,
}

pub(crate) struct HostObject {
    raw: NgNativeObject,
    release: ReleaseObject,
}

// SAFETY: The original host allows transfer and retirement of this exclusive handle on any thread.
unsafe impl Send for HostObject {}
// SAFETY: The sole original handle can only be relinquished by consuming or destroying this owner.
unsafe impl Sync for HostObject {}

impl HostObject {
    pub(super) const fn borrow(&self) -> NgNativeObject {
        self.raw
    }

    /// # Safety
    /// This exact original object retains the immutable selected extent until final release.
    pub(super) unsafe fn into_bytes(self, extent: ByteExtent) -> Bytes {
        Bytes::from_owner(HostBytes {
            extent,
            _owner: self,
        })
    }

    /// # Safety
    /// The shared original object retains this complete immutable extent.
    pub(super) unsafe fn shared_bytes(owner: Shared<Self>, extent: ByteExtent) -> Bytes {
        Bytes::from_owner(HostBytes {
            extent,
            _owner: owner,
        })
    }

    pub(super) fn into_raw(mut self) -> NgNativeObject {
        mem::replace(&mut self.raw, NgNativeObject::absent())
    }
}

pub(super) struct ByteExtent {
    data: NonNull<u8>,
    length: usize,
}

impl ByteExtent {
    pub(super) fn receive(raw: NgByteSlice, maximum: usize) -> Result<Self, u32> {
        let length = usize::try_from(raw.len).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        if length > maximum || length > isize::MAX as usize || (length != 0 && raw.data.is_null()) {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        Ok(Self {
            data: NonNull::new(raw.data.cast_mut()).unwrap_or_else(NonNull::dangling),
            length,
        })
    }

    /// # Safety
    /// This validated extent belongs to the live original object provided by the caller.
    pub(super) unsafe fn borrow<'a>(&self, _owner: &'a HostObject) -> &'a [u8] {
        // SAFETY: The retained original object covers the entire immutable extent.
        unsafe { slice::from_raw_parts(self.data.as_ptr(), self.length) }
    }
}

struct HostBytes<Owner> {
    extent: ByteExtent,
    _owner: Owner,
}

// SAFETY: The original host retains immutable data and a thread-safe final release.
unsafe impl<Owner: Send> Send for HostBytes<Owner> {}

impl<Owner> AsRef<[u8]> for HostBytes<Owner> {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: The exact original object retains the validated immutable extent.
        unsafe { slice::from_raw_parts(self.extent.data.as_ptr(), self.extent.length) }
    }
}

impl Drop for HostObject {
    fn drop(&mut self) {
        if !self.raw.handle.is_null() {
            // SAFETY: This still owns the original offer accepted from the creating host.
            let code = unsafe { (self.release)(self.raw) };
            if code != NG_STATUS_OK {
                tracing::error!(code, "host object retirement refused");
            }
        }
    }
}

// SAFETY: The issuing peer's functions are thread safe and the address remains retained.
unsafe impl Send for Call {}
// SAFETY: Shared observation cannot release the unique original address.
unsafe impl Sync for Call {}

impl Call {
    pub(super) fn dispatch(
        original: &ByteBudget,
        key: NgOperationKey,
        opcode: u32,
        bytes: Bytes,
        controls: Controls,
        expected: Expectation,
        begin: impl FnOnce(NgOperationRequest, *mut NgOperationHandle) -> u32,
    ) -> Result<Self, u32> {
        let receipt = Endpoint::new(original, || Receipt {
            key,
            bytes,
            original: original.clone(),
            expected,
            reply: Mutex::new_with_raw_mutex(
                Reception {
                    open: true,
                    outcome: None,
                },
                Spinlock::new(),
            ),
            changed: WaitQueue::new_with_raw_mutex(Spinlock::new()),
        })
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        let owner = receipt.callbacks();
        let input = &receipt.value().bytes;
        let request = NgOperationRequest {
            key,
            input: NgOperationInput {
                owner,
                bytes: if input.is_empty() {
                    NgByteSlice::absent()
                } else {
                    NgByteSlice {
                        data: input.as_ptr(),
                        len: input.len() as u64,
                    }
                },
                objects: [NgNativeObject::absent(); 2],
            },
            receiver: NgOperationReceiver {
                owner,
                finish: Some(complete),
            },
            operation: opcode,
            reserved: 0,
        };
        let mut output = ptr::null_mut();
        let status = begin(request, &mut output);
        receipt.close();
        match (status, NonNull::new(output)) {
            (NG_STATUS_OK, Some(handle)) => Ok(Self {
                controls,
                receipt,
                handle,
            }),
            (code, None) if code != NG_STATUS_OK => Err(code),
            _ => Err(NG_STATUS_INVALID_BUFFER),
        }
    }

    pub(super) fn confirm_consumption(&self, confirm: Signal) -> Result<(), u32> {
        // SAFETY: This unique owner retains the original callback and its issued handle.
        let code = unsafe { confirm(self.handle.as_ptr(), self.receipt.value().key) };
        if code == NG_STATUS_OK {
            Ok(())
        } else {
            Err(code)
        }
    }

    pub(super) async fn payload(&self) -> Result<Option<Shared<[u8]>>, u32> {
        match self.outcome().await? {
            Received::Payload(payload) => Ok(payload),
            Received::Object(_) => Err(NG_STATUS_INVALID_BUFFER),
        }
    }

    pub(super) async fn object(&self) -> Result<HostObject, u32> {
        match self.outcome().await? {
            Received::Object(object) => Ok(object),
            Received::Payload(_) => Err(NG_STATUS_INVALID_BUFFER),
        }
    }

    async fn outcome(&self) -> Outcome {
        let receipt = self.receipt.value();
        loop {
            let changed = receipt.changed.wait();
            let outcome = {
                let mut state = receipt.reply.lock();
                let outcome = state.outcome.take();
                if outcome.is_some() {
                    state.open = false;
                }
                outcome
            };
            if let Some(outcome) = outcome {
                return outcome;
            }
            let _ = changed.await;
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        let receipt = self.receipt.value();
        let request_cancel = {
            let mut state = receipt.reply.lock();
            let active = state.open && state.outcome.is_none();
            state.open = false;
            active
        };
        if request_cancel {
            // SAFETY: This still owns the sole issued handle for the original receipt.
            let _ = unsafe { (self.controls.cancel)(self.handle.as_ptr(), receipt.key) };
        }
        // SAFETY: Only the issuing peer physically releases this address.
        let status = unsafe { (self.controls.release)(self.handle.as_ptr()) };
        if status != NG_STATUS_OK {
            tracing::error!(status, "original host operation release refused");
        }
    }
}

unsafe extern "C" fn complete(
    context: *mut c_void,
    key: NgOperationKey,
    result: NgOperationOutcome,
) -> u32 {
    // SAFETY: The original peer holds the retained receipt through the callback.
    let Some(receipt) = (unsafe { Endpoint::<Receipt>::retained(context) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let stored = catch_unwind(AssertUnwindSafe(|| {
        let mut state = receipt.reply.lock();
        if key != receipt.key || !state.open || state.outcome.is_some() {
            return NG_STATUS_RESOURCE_RETIRED;
        }
        let no_bytes = result.bytes.data.is_null() && result.bytes.len == 0;
        let failure = result.status != NG_STATUS_OK
            && result.reserved == 0
            && result.object.is_absent()
            && no_bytes;
        let (reply, acknowledgement) = if failure {
            (Err(result.status), NG_STATUS_OK)
        } else {
            // SAFETY: The producer retains all advertised output through this callback.
            let copy = unsafe { receive_output(receipt, result, no_bytes) };
            let acknowledgement = match copy {
                Ok(_) => NG_STATUS_OK,
                Err(code) => code,
            };
            (copy, acknowledgement)
        };
        state.outcome = Some(reply);
        acknowledgement
    }));
    let status = stored.unwrap_or(NG_STATUS_PLUGIN_FAILURE);
    if status != NG_STATUS_RESOURCE_RETIRED {
        let _ = catch_unwind(AssertUnwindSafe(|| receipt.changed.wake_all()));
    }
    status
}

unsafe fn receive_output(receipt: &Receipt, result: NgOperationOutcome, no_bytes: bool) -> Outcome {
    if result.reserved != 0 || result.status != NG_STATUS_OK {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    match receipt.expected {
        Expectation::Payload if result.object.is_absent() => {
            // SAFETY: The producer retains this immutable payload through acknowledgement.
            unsafe { copy_reply(&receipt.original, result.bytes) }.map(Received::Payload)
        }
        Expectation::Object { kind, release }
            if no_bytes
                && result.object.reserved == 0
                && result.object.kind == kind
                && !result.object.handle.is_null() =>
        {
            Ok(Received::Object(HostObject {
                raw: result.object,
                release,
            }))
        }
        _ => Err(NG_STATUS_INVALID_BUFFER),
    }
}

unsafe fn copy_reply(
    original: &ByteBudget,
    bytes: NgByteSlice,
) -> Result<Option<Shared<[u8]>>, u32> {
    if bytes.data.is_null() && bytes.len == 0 {
        return Ok(None);
    }
    let length = usize::try_from(bytes.len).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    if bytes.data.is_null() || length > isize::MAX as usize || length > original.limit() {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    // SAFETY: This immutable range remains borrowed until the receiver returns.
    let data = unsafe { slice::from_raw_parts(bytes.data, length) };
    Shared::try_from_slice(original, data)
        .map(Some)
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)
}
