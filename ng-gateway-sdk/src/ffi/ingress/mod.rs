//! Native business ingress preserves original timing and the host's real durable receipt.

mod receipt;

use super::{
    abi::{
        NgByteSlice, NgHostNorthwardIngress, NgIngressReceipt, NgNorthwardSubmission,
        NgOperationHandle, NgOperationKey, NgOperationRequest, NgReservedNorthwardSubmission,
        NG_HOST_NORTHWARD_RESERVE, NG_HOST_NORTHWARD_SUBMIT, NG_OBJECT_INGRESS_RESERVATION,
        NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED,
    },
    client::{Call, Controls, Expectation, HostObject, ReleaseObject},
    operation::Retained,
    wire,
};
use crate::{
    admission::ByteBudget,
    error::{NorthwardError, NorthwardResult},
    northward::{model::WritePoint, NorthwardEvent, NorthwardInput},
};

use bytes::Bytes;
use ng_gateway_models::broker::IngressReceipt;
use std::{
    ffi::c_void,
    io::ErrorKind as StdErrorKind,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

type Now = unsafe extern "C" fn(*mut c_void, *mut u64) -> u32;
type Submit =
    unsafe extern "C" fn(*mut c_void, NgNorthwardSubmission, *mut NgOperationHandle) -> u32;

type Reserve = unsafe extern "C" fn(*mut c_void, NgOperationRequest, *mut NgOperationHandle) -> u32;
type PublishReserved = unsafe extern "C" fn(*mut c_void, NgReservedNorthwardSubmission) -> u32;

/// The publishing component's retained application ingress and monotonic host clock.
pub struct NativeNorthwardIngress {
    endpoint: Retained,
    original: ByteBudget,
    generation: NonZeroU64,
    next_operation: AtomicU64,
    installed_at: Instant,
    now: Now,
    submit: Submit,
    reserve: Reserve,
    publish_reserved: PublishReserved,
    release_reservation: ReleaseObject,
    controls: Controls,
}

impl NativeNorthwardIngress {
    /// Retain the trusted host's canonical app-scoped event sink.
    ///
    /// # Safety
    /// The complete table belongs to the installing host and is callable through the retained context.
    pub unsafe fn from_abi(
        raw: NgHostNorthwardIngress,
        original: &ByteBudget,
    ) -> NorthwardResult<Self> {
        let (
            Some(generation),
            Some(now),
            Some(submit),
            Some(reserve),
            Some(publish_reserved),
            Some(release_reservation),
            Some(cancel),
            Some(release),
        ) = (
            NonZeroU64::new(raw.generation),
            raw.now_ns,
            raw.submit,
            raw.reserve,
            raw.publish_reserved,
            raw.release_reservation,
            raw.cancel,
            raw.release,
        )
        else {
            return Err(transport_error(NG_STATUS_INVALID_BUFFER));
        };
        // SAFETY: The caller keeps the original context published until it is retained here.
        let endpoint = unsafe { Retained::open(raw.owner) }.map_err(transport_error)?;
        Ok(Self {
            endpoint,
            original: original.clone(),
            generation,
            next_operation: AtomicU64::new(1),
            installed_at: Instant::now(),
            now,
            submit,
            reserve,
            publish_reserved,
            release_reservation,
            controls: Controls { cancel, release },
        })
    }

    /// Observe whether the original app still has its live ingress receiver.
    pub fn is_closed(&self) -> bool {
        let mut tick = 0;
        // SAFETY: This retains the original host, and the output is exclusively borrowed.
        let status = unsafe { (self.now)(self.endpoint.context(), &mut tick) };
        status != NG_STATUS_OK
    }

    /// Only the complete tagged journal outcome can acknowledge a broker control.
    pub async fn forward(&self, input: NorthwardInput) -> NorthwardResult<IngressReceipt> {
        let durable = input.requires_receipt();
        let call = self.dispatch(&input)?;
        drop(input);
        let bytes = call
            .payload()
            .await
            .map_err(transport_error)?
            .ok_or_else(|| transport_error(NG_STATUS_INVALID_BUFFER))?;
        let receipt = NgIngressReceipt::try_from(bytes.as_ref())
            .and_then(IngressReceipt::try_from)
            .map_err(transport_error)?;
        if matches!(receipt, IngressReceipt::Queued) == durable {
            return Err(transport_error(NG_STATUS_INVALID_BUFFER));
        }
        Ok(receipt)
    }

    /// Reserve an original native queue slot for response-owned dispatch.
    pub async fn reserve_write(&self) -> NorthwardResult<NativeIngressReservation<'_>> {
        let call = Call::dispatch(
            &self.original,
            self.next_key()?,
            NG_HOST_NORTHWARD_RESERVE,
            Bytes::new(),
            self.controls,
            Expectation::Object {
                kind: NG_OBJECT_INGRESS_RESERVATION,
                release: self.release_reservation,
            },
            |request, output| {
                // SAFETY: The original app context remains retained during reservation dispatch.
                unsafe { (self.reserve)(self.endpoint.context(), request, output) }
            },
        )
        .map_err(transport_error)?;
        let slot = call.object().await.map_err(transport_error)?;
        Ok(NativeIngressReservation {
            ingress: self,
            slot,
        })
    }

    fn dispatch(&self, event: &NorthwardInput) -> NorthwardResult<Call> {
        let key = self.next_key()?;
        let (bytes, received_ns) = self.encode(event)?;
        Call::dispatch(
            &self.original,
            key,
            NG_HOST_NORTHWARD_SUBMIT,
            bytes,
            self.controls,
            Expectation::Payload,
            |request, output| {
                // SAFETY: App authority and request/receiver lifetimes stay live through dispatch.
                unsafe {
                    (self.submit)(
                        self.endpoint.context(),
                        NgNorthwardSubmission {
                            request,
                            received_ns,
                            flags: 0,
                            reserved: 0,
                        },
                        output,
                    )
                }
            },
        )
        .map_err(transport_error)
    }

    fn next_key(&self) -> NorthwardResult<NgOperationKey> {
        Ok(NgOperationKey {
            id: self
                .next_operation
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| transport_error(NG_STATUS_RESOURCE_LIMIT))?,
            generation: self.generation.get(),
        })
    }

    fn encode(&self, event: &NorthwardInput) -> NorthwardResult<(Bytes, u64)> {
        let bytes = wire::json(&self.original, event).map_err(|error| match error.kind() {
            StdErrorKind::OutOfMemory => transport_error(NG_STATUS_RESOURCE_LIMIT),
            _ => NorthwardError::SerializationError {
                reason: error.to_string(),
            },
        })?;
        let mut now = 0;
        // SAFETY: The original host context and exclusive tick output stay live through this call.
        let status = unsafe { (self.now)(self.endpoint.context(), &mut now) };
        if status != NG_STATUS_OK {
            return Err(transport_error(status));
        }
        let received = match &event.event {
            Ok(NorthwardEvent::WritePoint(request)) => Some(request.received_at),
            Ok(NorthwardEvent::CommandReceived(command)) => Some(command.received_at),
            Ok(NorthwardEvent::RpcResponseReceived(_)) | Err(_) => None,
        };
        let received_ns = match received {
            Some(received) => receipt_tick(self.installed_at, received, now, Instant::now())?,
            None => now,
        };
        Ok((bytes, received_ns))
    }
}

/// The host's epoch precedes installation. The elapsed time between native installation
/// and the event is therefore a lower bound on the actual host tick. Sampling local
/// time *after* the host callback gives a second lower bound, which can become negative
/// under preemption. Neither bound grants a later deadline than the real arrival.
fn receipt_tick(
    installed: Instant,
    received: Instant,
    host_now: u64,
    after: Instant,
) -> NorthwardResult<u64> {
    let since_install = received
        .checked_duration_since(installed)
        .ok_or_else(|| transport_error(NG_STATUS_RESOURCE_RETIRED))?;
    let age = after
        .checked_duration_since(received)
        .ok_or_else(|| transport_error(NG_STATUS_INVALID_BUFFER))?;
    let nanos = |duration: Duration| {
        u64::try_from(duration.as_nanos()).map_err(|_| transport_error(NG_STATUS_INVALID_BUFFER))
    };
    let earliest = nanos(since_install)?;
    if earliest > host_now {
        return Err(transport_error(NG_STATUS_INVALID_BUFFER));
    }
    Ok(earliest.max(host_now.saturating_sub(nanos(age)?)))
}

#[cfg(test)]
#[path = "../../../tests/unit/ingress_clock.rs"]
mod clock_tests;

/// An exclusive slot held in the original host queue.
pub struct NativeIngressReservation<'ingress> {
    ingress: &'ingress NativeNorthwardIngress,
    slot: HostObject,
}

impl NativeIngressReservation<'_> {
    /// Publish through the original slot without adding another queue wait.
    pub fn submit(self, request: WritePoint) -> NorthwardResult<()> {
        let timeout_ms = request.timeout_ms;
        let event = NorthwardEvent::WritePoint(request);
        let (bytes, received_ns) = self.ingress.encode(&event.into())?;
        let submission = NgReservedNorthwardSubmission {
            reservation: self.slot.into_raw(),
            received_ns,
            bytes: NgByteSlice {
                data: bytes.as_ptr(),
                len: bytes.len() as u64,
            },
        };
        // SAFETY: The original host consumes this issued slot even if publication is refused.
        let status =
            unsafe { (self.ingress.publish_reserved)(self.ingress.endpoint.context(), submission) };
        match (status, timeout_ms) {
            (NG_STATUS_OK, _) => Ok(()),
            (NG_STATUS_EXPIRED, Some(timeout_ms)) => Err(NorthwardError::Timeout {
                timeout_ms,
                operation: "reserved native northward publication".into(),
            }),
            (code, _) => Err(transport_error(code)),
        }
    }
}

fn transport_error(status: u32) -> NorthwardError {
    match status {
        NG_STATUS_RESOURCE_LIMIT => NorthwardError::ResourceExhausted {
            resource: "native northward ingress".into(),
        },
        NG_STATUS_RESOURCE_RETIRED => NorthwardError::NotConnected,
        code => NorthwardError::RuntimeError {
            reason: format!("Native northward ingress returned status {code}"),
        },
    }
}
