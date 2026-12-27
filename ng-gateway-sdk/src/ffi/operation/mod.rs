//! Native asynchronous work, retained inputs, and one original-owner terminal receipt.

use super::{
    abi::{
        NgByteSlice, NgNativeObject, NgOperationHandle, NgOperationInput, NgOperationKey,
        NgOperationOutcome, NgOperationReceiver, NgOperationRequest, NgRetainedContext,
        NG_DELIVERY_RECEIPT_SIZE, NG_STATUS_CANCELLED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
        NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
    },
    object::OfferedObject,
    owned,
};
use crate::{
    admission::{future::AdmittedFuture, ByteBudget},
    allocation::Shared,
    cancellation::Authority,
    ffi::owned::Prepared,
};
use bytes::Bytes;
use maitake_sync::{blocking::Mutex, spin::Spinlock};
use std::{
    ffi::c_void,
    fmt::Arguments,
    future::Future,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice,
    sync::Arc,
};
use tokio::{runtime::Handle, task::JoinHandle};

type ContextCall = unsafe extern "C" fn(*mut c_void) -> u32;
type Finish = unsafe extern "C" fn(*mut c_void, NgOperationKey, NgOperationOutcome) -> u32;

pub(crate) struct Retained {
    context: *mut c_void,
    release: ContextCall,
}

impl Retained {
    pub(super) unsafe fn open(raw: NgRetainedContext) -> Result<Self, u32> {
        let (Some(retain), Some(release)) = (raw.retain, raw.release) else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        if raw.context.is_null() {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        // SAFETY: The host retains the context while dispatching this operation.
        let status = unsafe { retain(raw.context) };
        if status != NG_STATUS_OK {
            return Err(status);
        }
        Ok(Self {
            context: raw.context,
            release,
        })
    }

    pub(super) const fn context(&self) -> *mut c_void {
        self.context
    }
}

// SAFETY: The accepted host table permits retention, delivery and release on native workers.
unsafe impl Send for Retained {}
// SAFETY: The caller guarantees thread-safe access while this reference is live.
unsafe impl Sync for Retained {}

impl Drop for Retained {
    fn drop(&mut self) {
        // SAFETY: This value owns exactly one host-retained reference.
        if unsafe { (self.release)(self.context) } != NG_STATUS_OK {
            tracing::error!("native operation host context refused release");
        }
    }
}

/// Call-borrowed data promoted to an asynchronously retained native input.
pub struct Input {
    bytes: NgByteSlice,
    objects: [NgNativeObject; 2],
    length: usize,
    owner: Retained,
}

impl Input {
    unsafe fn open(raw: NgOperationInput, limit: usize) -> Result<Self, u32> {
        let length = usize::try_from(raw.bytes.len).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        if length > limit || length > isize::MAX as usize {
            return Err(NG_STATUS_RESOURCE_LIMIT);
        }
        if length != 0 && raw.bytes.data.is_null() {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        // SAFETY: The host guarantees immutable backing after a successful retain.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            bytes: raw.bytes,
            objects: raw.objects,
            length,
            owner,
        })
    }

    /// Borrow this operation's immutable input through the original owner's retention.
    pub fn bytes(&self) -> &[u8] {
        if self.length == 0 {
            return &[];
        }
        // SAFETY: The retained host backing remains immutable for the whole borrow.
        unsafe { slice::from_raw_parts(self.bytes.data, self.length) }
    }

    /// Borrow the original caller context for a callback while this operation retains it.
    pub fn context(&self) -> *mut c_void {
        self.owner.context()
    }

    /// Both addresses remain owned by this operation's retained host input.
    pub(super) const fn objects(&self) -> [NgNativeObject; 2] {
        self.objects
    }
}

impl AsRef<[u8]> for Input {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

// SAFETY: The address refers to immutable bytes retained on the originating host.
unsafe impl Send for Input {}

/// Locally owned result. The host can accept its offered configuration.
pub struct Reply {
    status: u32,
    bytes: Option<ReplyBytes>,
    object: Option<OfferedObject>,
    acknowledgement: Option<Arc<dyn Acknowledgement>>,
}

enum ReplyBytes {
    Owned(Bytes),
    DeliveryReceipt([u8; NG_DELIVERY_RECEIPT_SIZE]),
}

impl ReplyBytes {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::DeliveryReceipt(receipt) => receipt,
        }
    }
}

/// An owning service records successful delivery after the original peer accepts the receipt.
pub trait Acknowledgement: Send + Sync + 'static {
    /// Confirm the first successful handoff of this result.
    fn accept(&self);
}

/// Select whether the original consumer separately confirms a delivered result.
#[derive(Clone, Copy)]
pub enum AcknowledgementMode {
    /// Publish the terminal result without a second receipt.
    Direct,
    /// Keep the real service receipt until the consumer explicitly accepts the result.
    AfterConsumption,
}

type Confirmation = Mutex<Option<Arc<dyn Acknowledgement>>, Spinlock>;

impl Reply {
    /// Report a result without any byte payload or transferable object.
    pub const fn status(status: u32) -> Self {
        Self {
            status,
            bytes: None,
            object: None,
            acknowledgement: None,
        }
    }

    /// Report a result whose byte backing is already owned and retained.
    pub fn bytes(status: u32, bytes: Bytes) -> Self {
        Self {
            status,
            bytes: Some(ReplyBytes::Owned(bytes)),
            object: None,
            acknowledgement: None,
        }
    }

    pub(super) fn delivery_receipt(bytes: [u8; NG_DELIVERY_RECEIPT_SIZE]) -> Self {
        Self {
            status: NG_STATUS_OK,
            bytes: Some(ReplyBytes::DeliveryReceipt(bytes)),
            object: None,
            acknowledgement: None,
        }
    }

    /// Offer ownership back to the original receiver on successful acknowledgement.
    pub fn offered(object: OfferedObject) -> Self {
        Self {
            status: NG_STATUS_OK,
            bytes: None,
            object: Some(object),
            acknowledgement: None,
        }
    }

    /// Retain the service receipt through completion and confirm only after acceptance.
    pub fn with_acknowledgement(
        mut self,
        acknowledgement: Option<Arc<dyn Acknowledgement>>,
    ) -> Self {
        self.acknowledgement = acknowledgement;
        self
    }

    pub(super) fn diagnostic(status: u32, budget: &ByteBudget, detail: Arguments<'_>) -> Self {
        match budget.format(detail) {
            Ok(bytes) => Self::bytes(status, Bytes::from_owner(bytes)),
            Err(_) => Self::status(status),
        }
    }

    fn outcome(&self) -> NgOperationOutcome {
        let bytes = self.bytes.as_ref().map(ReplyBytes::as_slice).map_or_else(
            NgByteSlice::absent,
            |value| NgByteSlice {
                data: value.as_ptr(),
                len: value.len() as u64,
            },
        );
        NgOperationOutcome {
            status: self.status,
            reserved: 0,
            bytes,
            object: self
                .object
                .as_ref()
                .map_or_else(NgNativeObject::absent, OfferedObject::offer),
        }
    }
}

struct Receiver {
    owner: Retained,
    complete: Finish,
}

impl Receiver {
    unsafe fn open(raw: NgOperationReceiver) -> Result<Self, u32> {
        let complete = raw.finish.ok_or(NG_STATUS_INVALID_BUFFER)?;
        // SAFETY: The host supplies a callback context valid through its paired release.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self { owner, complete })
    }

    fn deliver(&self, key: NgOperationKey, mut reply: Reply, confirmation: Option<&Confirmation>) {
        if let Some(confirmation) = confirmation {
            // The peer may accept immediately after publishing its own received bytes.
            *confirmation.lock() = reply.acknowledgement.take();
        }
        // SAFETY: The owner and the terminal payload remain live for this synchronous call.
        let status = unsafe { (self.complete)(self.owner.context, key, reply.outcome()) };
        if status == NG_STATUS_OK {
            if let Some(object) = reply.object.take() {
                object.accepted();
            }
            // Direct replies are confirmed by the accepting callback. Two-phase
            // consumers already transferred their receipt into confirmation above.
            if let Some(receipt) = reply.acknowledgement.take() {
                receipt.accept();
            }
        } else {
            if let Some(confirmation) = confirmation {
                let refused = confirmation.lock().take();
                drop(refused);
            }
            if !matches!(
                status,
                NG_STATUS_RESOURCE_RETIRED | NG_STATUS_RESOURCE_LIMIT
            ) {
                tracing::error!(
                    status,
                    id = key.id,
                    generation = key.generation,
                    "native terminal receiver refused completion"
                );
            }
        }
    }
}

struct Completion {
    key: NgOperationKey,
    receiver: Option<Receiver>,
    confirmation: Option<Shared<Confirmation>>,
}

impl Completion {
    fn finish(mut self, reply: Reply) {
        if let Some(receiver) = self.receiver.take() {
            receiver.deliver(self.key, reply, self.confirmation.as_deref());
        }
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        if let Some(receiver) = self.receiver.take() {
            receiver.deliver(
                self.key,
                Reply::status(NG_STATUS_PLUGIN_FAILURE),
                self.confirmation.as_deref(),
            );
        }
    }
}

struct Pending {
    input: Input,
    completion: Completion,
}

struct Control {
    key: NgOperationKey,
    cancel: Authority,
    confirmation: Option<Shared<Confirmation>>,
    _task: JoinHandle<()>,
}

/// Admit and start one operation on the runtime that owns the actual work.
///
/// # Safety
/// The host must supply live, retainable input and receiver contexts and an exclusive output.
pub unsafe fn start<F>(
    runtime: &Handle,
    budget: &ByteBudget,
    request: NgOperationRequest,
    output: *mut NgOperationHandle,
    acknowledgement: AcknowledgementMode,
    work: impl FnOnce(Input, Authority) -> F + Send + 'static,
) -> u32
where
    F: Future<Output = Reply> + Send + 'static,
{
    // SAFETY: This entry keeps the original callback and output requirements.
    unsafe {
        dispatch(
            runtime,
            budget,
            request,
            output,
            acknowledgement,
            false,
            work,
        )
    }
}

/// Admit already-observed progress whose original host must receive it even if the waiter leaves.
///
/// # Safety
/// The host must supply live, retainable input and receiver contexts and an exclusive output.
pub unsafe fn start_durable<F>(
    runtime: &Handle,
    budget: &ByteBudget,
    request: NgOperationRequest,
    output: *mut NgOperationHandle,
    work: impl FnOnce(Input) -> F + Send + 'static,
) -> u32
where
    F: Future<Output = Reply> + Send + 'static,
{
    // SAFETY: This entry keeps the original callback and output requirements.
    unsafe {
        dispatch(
            runtime,
            budget,
            request,
            output,
            AcknowledgementMode::Direct,
            true,
            move |input, _| work(input),
        )
    }
}

unsafe fn dispatch<F>(
    runtime: &Handle,
    budget: &ByteBudget,
    request: NgOperationRequest,
    output: *mut NgOperationHandle,
    acknowledgement: AcknowledgementMode,
    durable: bool,
    work: impl FnOnce(Input, Authority) -> F + Send + 'static,
) -> u32
where
    F: Future<Output = Reply> + Send + 'static,
{
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: A synchronous start owns this slot exclusively.
    unsafe { output.write(ptr::null_mut()) };
    if request.key.id == 0 || request.key.generation == 0 || request.reserved != 0 {
        return NG_STATUS_INVALID_BUFFER;
    }
    let started = (|| {
        let control = Prepared::<Control>::new(budget).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        let cancel = Authority::new(budget.clone()).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        let confirmation = match acknowledgement {
            AcknowledgementMode::Direct => None,
            AcknowledgementMode::AfterConsumption => Some(
                Shared::try_new(budget, || Mutex::new_with_raw_mutex(None, Spinlock::new()))
                    .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?,
            ),
        };
        let reply_confirmation = confirmation.clone();
        // SAFETY: Both contexts are kept live by the host until retained here.
        let input = unsafe { Input::open(request.input, budget.limit()) }?;
        // SAFETY: The original receiver remains valid until this synchronous retention succeeds.
        let receiver = unsafe { Receiver::open(request.receiver) }?;
        let worker = cancel.clone();
        let key = request.key;
        let future = AdmittedFuture::new(budget, move || {
            let pending = Pending {
                input,
                completion: Completion {
                    key,
                    receiver: Some(receiver),
                    confirmation: reply_confirmation,
                },
            };
            async move {
                let Pending { input, completion } = pending;
                let reply = if !durable && worker.is_cancelled() {
                    drop(input);
                    Reply::status(NG_STATUS_CANCELLED)
                } else {
                    work(input, worker).await
                };
                completion.finish(reply);
            }
        })
        .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
        let task = runtime.spawn(future);
        Ok::<_, u32>(control.publish(Control {
            key,
            cancel,
            confirmation,
            _task: task,
        }))
    })();
    match started {
        Ok(raw) => {
            // SAFETY: Publication is the last access to the host's exclusive slot.
            unsafe { output.write(raw) };
            NG_STATUS_OK
        }
        Err(status) => status,
    }
}

/// Confirm actual peer consumption of one original operation result.
///
/// # Safety
/// The original handle remains alive through this callback and cannot be retired concurrently.
pub unsafe extern "C" fn acknowledge(handle: NgOperationHandle, key: NgOperationKey) -> u32 {
    // SAFETY: The issuing adapter lends its exact live operation.
    let Some(control) = (unsafe { owned::borrow::<Control>(handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if key != control.key {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let Some(acknowledgement) = control
        .confirmation
        .as_ref()
        .and_then(|confirmation| confirmation.lock().take())
    else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    match catch_unwind(AssertUnwindSafe(|| acknowledgement.accept())) {
        Ok(()) => NG_STATUS_OK,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

/// Request cancellation for the exact original operation, without detaching its work.
///
/// # Safety
/// The handle is live and cannot be released during the call.
pub unsafe extern "C" fn cancel(handle: NgOperationHandle, key: NgOperationKey) -> u32 {
    // SAFETY: Only the originating image may inspect this borrowed live handle.
    let Some(control) = (unsafe { owned::borrow::<Control>(handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if key != control.key {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    control.cancel.cancel();
    NG_STATUS_OK
}

/// Retire the operation handle. An accepted worker keeps its own input and receipt.
///
/// # Safety
/// The caller transfers the sole outstanding handle after all synchronous borrows have left.
pub unsafe extern "C" fn release(handle: NgOperationHandle) -> u32 {
    // SAFETY: This adapter is the only owner permitted to retire its control allocation.
    if unsafe { owned::retire::<Control>(handle) } {
        NG_STATUS_OK
    } else {
        NG_STATUS_INVALID_BUFFER
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/ffi/operation.rs"]
mod tests;
