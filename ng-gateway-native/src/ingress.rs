//! The host retains each admitted event and confirms durable control only from the real receipt.

use crate::{budget::HostBudgetProvider, endpoint::Endpoint, northward_instance::decoded_storage};
use bytes::Bytes;
use mpsc::Sender;
use ng_gateway_models::broker::IngressReceipt;
use ng_gateway_runtime::{admission::ByteBudget, cancellation::Authority};
use ng_gateway_sdk::{
    admission::{ByteBudget as SdkBudget, DataLease},
    allocation::{BackingOwner, Shared},
    ffi::{
        abi::{
            NgHostNorthwardIngress, NgIngressReceipt, NgNorthwardSubmission, NgOperationHandle,
            NgOperationRequest, NgReservedNorthwardSubmission, NG_HOST_NORTHWARD_RESERVE,
            NG_HOST_NORTHWARD_SUBMIT, NG_INGRESS_RECEIPT_SIZE, NG_STATUS_CANCELLED,
            NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
            NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
        },
        object::{self, PreparedIngressReservation},
        operation::{self, AcknowledgementMode, Reply},
    },
    northward::{IngressStorage, NorthwardEvent, NorthwardIngress, NorthwardInput},
};
use std::{
    ffi::c_void,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    num::NonZeroU64,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::mpsc};

struct Installed {
    original: SdkBudget,
    runtime: Handle,
    generation: NonZeroU64,
    owner_id: NonZeroU64,
    epoch: Instant,
    events: Sender<NorthwardIngress>,
    max_payload: Arc<dyn Fn() -> usize + Send + Sync>,
    stop: Authority,
}

static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

/// One installed app ingress with a host monotonic epoch and exact source queue.
pub struct NorthwardIngressProvider {
    endpoint: Endpoint<Installed>,
}

impl NorthwardIngressProvider {
    /// Install only the actual app's queue and its current host input policy.
    pub fn new(
        original: &ByteBudget,
        runtime: Handle,
        generation: NonZeroU64,
        events: Sender<NorthwardIngress>,
        max_payload: Arc<dyn Fn() -> usize + Send + Sync>,
    ) -> StdResult<Self> {
        let owner_id = NEXT_OWNER
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .ok()
            .and_then(NonZeroU64::new)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let stop = Authority::new(original.clone()).map_err(|_| StdErrorKind::OutOfMemory)?;
        let allocation = HostBudgetProvider::retained_sdk(original)?;
        let endpoint = Endpoint::new(original, || Installed {
            original: allocation,
            runtime,
            generation,
            owner_id,
            epoch: Instant::now(),
            events,
            max_payload,
            stop,
        })?;
        Ok(Self { endpoint })
    }

    /// Publish the bound app context for the native peer to retain during initialization.
    pub fn callbacks(&self) -> NgHostNorthwardIngress {
        NgHostNorthwardIngress {
            owner: self.endpoint.callbacks(),
            generation: self.endpoint.value().generation.get(),
            now_ns: Some(now_ns),
            submit: Some(submit),
            reserve: Some(reserve),
            publish_reserved: Some(publish_reserved),
            release_reservation: Some(object::release),
            cancel: Some(operation::cancel),
            release: Some(operation::release),
        }
    }

    /// Stop pending transports before they admit new events to the original app.
    pub fn close(&self) {
        self.endpoint.close();
        self.endpoint.value().stop.cancel();
    }
}

impl Drop for NorthwardIngressProvider {
    fn drop(&mut self) {
        self.close();
    }
}

unsafe extern "C" fn now_ns(context: *mut c_void, output: *mut u64) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The installed peer retains its exact host context through the clock call.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    if installed.events.is_closed() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let Ok(now) = u64::try_from(installed.epoch.elapsed().as_nanos()) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    // SAFETY: The caller exclusively lends this fixed-width result.
    unsafe { output.write(now) };
    NG_STATUS_OK
}

unsafe extern "C" fn submit(
    context: *mut c_void,
    submission: NgNorthwardSubmission,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The exclusive output stays live only until this dispatch returns.
    unsafe { output.write(ptr::null_mut()) };
    // SAFETY: The peer retains the exact live installed context through dispatch.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    let request = submission.request;
    if request.key.generation != installed.generation.get() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    if request.operation != NG_HOST_NORTHWARD_SUBMIT
        || submission.flags != 0
        || submission.reserved != 0
        || request.input.objects.iter().any(|item| !item.is_absent())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    let Some(received) = received_at(installed.epoch, submission.received_ns) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        let Ok(length) = usize::try_from(request.input.bytes.len) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        if length == 0 || length > (installed.max_payload)() {
            return NG_STATUS_RESOURCE_LIMIT;
        }
        let events = installed.events.clone();
        let original = installed.original.clone();
        let stop = installed.stop.clone();
        // SAFETY: The C caller supplies retained input and receiving contexts.
        unsafe {
            operation::start(
                &installed.runtime,
                &installed.original,
                request,
                output,
                AcknowledgementMode::Direct,
                move |input, cancel| async move {
                    let (event, transport) = match decode(&original, input.bytes(), received) {
                        Ok(decoded) => decoded,
                        Err(code) => return Reply::status(code),
                    };
                    let (ingress, receipt) = NorthwardIngress::open(event);
                    let sent = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Reply::status(NG_STATUS_CANCELLED),
                        _ = stop.cancelled() => return Reply::status(NG_STATUS_RESOURCE_RETIRED),
                        sent = events.send(ingress.with_transport(transport)) => sent,
                    };
                    if sent.is_err() {
                        return Reply::status(NG_STATUS_RESOURCE_RETIRED);
                    }
                    let outcome = match receipt {
                        None => IngressReceipt::Queued,
                        Some(wait) => tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Reply::status(NG_STATUS_CANCELLED),
                            _ = stop.cancelled() => IngressReceipt::Unknown,
                            completed = wait => completed.unwrap_or(IngressReceipt::Unknown),
                        },
                    };
                    let Some(credit) = original.reserve(NG_INGRESS_RECEIPT_SIZE) else {
                        return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                    };
                    let bytes =
                        <[u8; NG_INGRESS_RECEIPT_SIZE]>::from(NgIngressReceipt::from(outcome));
                    Reply::bytes(
                        NG_STATUS_OK,
                        Bytes::from_owner(BackingOwner::new(bytes, credit)),
                    )
                },
            )
        }
    }));
    result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

unsafe extern "C" fn reserve(
    context: *mut c_void,
    request: NgOperationRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The caller exclusively lends the result until this dispatch returns.
    unsafe { output.write(ptr::null_mut()) };
    // SAFETY: The requesting peer retains the exact installed app context.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    if request.key.generation != installed.generation.get() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    if request.operation != NG_HOST_NORTHWARD_RESERVE
        || request.input.bytes.len != 0
        || !request.input.bytes.data.is_null()
        || request.input.objects.iter().any(|item| !item.is_absent())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let Ok(storage) = PreparedIngressReservation::new(&installed.original) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        let events = installed.events.clone();
        let stop = installed.stop.clone();
        let owner = installed.owner_id;
        // SAFETY: The caller supplies its retained request and receiver contexts.
        unsafe {
            operation::start(
                &installed.runtime,
                &installed.original,
                request,
                output,
                AcknowledgementMode::Direct,
                move |input, cancel| async move {
                    let reserved = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Reply::status(NG_STATUS_CANCELLED),
                        _ = stop.cancelled() => return Reply::status(NG_STATUS_RESOURCE_RETIRED),
                        reserved = events.reserve_owned() => reserved,
                    };
                    drop(input);
                    match reserved {
                        Ok(permit) => Reply::offered(storage.publish(owner, permit)),
                        Err(_) => Reply::status(NG_STATUS_RESOURCE_RETIRED),
                    }
                },
            )
        }
    }));
    result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

unsafe extern "C" fn publish_reserved(
    context: *mut c_void,
    submission: NgReservedNorthwardSubmission,
) -> u32 {
    // SAFETY: The peer exclusively transfers a live slot from this host on every call.
    let Some(reservation) = (unsafe { object::take_ingress_reservation(submission.reservation) })
    else {
        return NG_STATUS_INVALID_BUFFER;
    };
    // SAFETY: The publishing peer retains this original installed app context through the call.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    if reservation.owner != installed.owner_id {
        return NG_STATUS_INVALID_BUFFER;
    }
    let Ok(length) = usize::try_from(submission.bytes.len) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    if length == 0 || submission.bytes.data.is_null() || length > isize::MAX as usize {
        return NG_STATUS_INVALID_BUFFER;
    }
    let Some(received) = received_at(installed.epoch, submission.received_ns) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        if length > (installed.max_payload)() {
            return NG_STATUS_RESOURCE_LIMIT;
        }
        // SAFETY: The producer lends this immutable event during synchronous publication.
        let bytes = unsafe { slice::from_raw_parts(submission.bytes.data, length) };
        let (event, transport) = match decode(&installed.original, bytes, received) {
            Ok(decoded) => decoded,
            Err(code) => return code,
        };
        if installed.stop.is_cancelled() || installed.events.is_closed() {
            return NG_STATUS_RESOURCE_RETIRED;
        }
        // Reserved service calls require their final WritePointResponse. A broker
        // input must not use this synchronous path to bypass journal acknowledgement.
        let NorthwardInput {
            event: Ok(NorthwardEvent::WritePoint(request)),
            broker: None,
        } = event
        else {
            return NG_STATUS_INVALID_BUFFER;
        };
        let timeout_ms = request.timeout_ms;
        let event = NorthwardEvent::WritePoint(request);
        if let Some(timeout_ms) = timeout_ms {
            let Some(deadline) = received.checked_add(Duration::from_millis(timeout_ms)) else {
                return NG_STATUS_INVALID_BUFFER;
            };
            if Instant::now() >= deadline {
                return NG_STATUS_EXPIRED;
            }
        }
        let ingress = NorthwardIngress::from(event).with_transport(transport);
        drop(reservation.map(|reservation| reservation.permit.send(ingress)));
        NG_STATUS_OK
    }));
    result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

fn received_at(epoch: Instant, nanos: u64) -> Option<Instant> {
    epoch
        .checked_add(Duration::from_nanos(nanos))
        .filter(|received| *received <= Instant::now())
}

fn decode(
    original: &SdkBudget,
    bytes: &[u8],
    received: Instant,
) -> Result<(NorthwardInput, IngressStorage), u32> {
    let bound = decoded_storage::<NorthwardInput>(bytes).ok_or(NG_STATUS_RESOURCE_LIMIT)?;
    let mut credit = original
        .reserve(bound.peak)
        .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
    let mut event: NorthwardInput =
        serde_json::from_slice(bytes).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    if event
        .broker
        .as_ref()
        .is_some_and(|stamp| !stamp.position.validate())
        || (event.event.is_err() && event.broker.is_none())
    {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    match &mut event.event {
        Ok(NorthwardEvent::CommandReceived(command)) => command.received_at = received,
        Ok(NorthwardEvent::WritePoint(request)) => request.received_at = received,
        Ok(NorthwardEvent::RpcResponseReceived(_)) | Err(_) => {}
    }
    if !credit.shrink_to(bound.retained) {
        return Err(NG_STATUS_RESOURCE_LIMIT);
    }
    let receiving = Shared::try_new(original, || DataLease::from(credit))
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    Ok((
        event,
        IngressStorage {
            wire_bytes: bytes.len(),
            receiving,
        },
    ))
}
