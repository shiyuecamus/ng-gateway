//! Native business ingress preserves original timing and the host's real durable receipt.

use super::{
    abi::{
        NgByteSlice, NgHostNorthwardIngress, NgNorthwardSubmission, NgOperationHandle,
        NgOperationKey, NgOperationRequest, NgReservedNorthwardSubmission,
        NG_HOST_NORTHWARD_RESERVE, NG_HOST_NORTHWARD_SUBMIT, NG_INGRESS_DURABLE_RECEIPT,
        NG_OBJECT_INGRESS_RESERVATION, NG_STATUS_CONTROL_RECEIPT_MISSING, NG_STATUS_EXPIRED,
        NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED,
    },
    client::{Call, Controls, Expectation, HostObject, ReleaseObject},
    operation::Retained,
    wire,
};
use crate::{
    admission::ByteBudget,
    error::{NorthwardError, NorthwardResult},
    northward::{NorthwardEvent, NorthwardIngress},
};

use bytes::Bytes;
use std::{
    ffi::c_void,
    io::ErrorKind as StdErrorKind,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};
use uuid::Uuid;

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

    /// Transfer the event and complete its local waiter only from the original host receipt.
    pub async fn forward(&self, ingress: NorthwardIngress) -> NorthwardResult<()> {
        let (event, receipt, transport) = ingress.into_parts();
        let call = self.dispatch(&event, receipt.is_some())?;
        drop(event);
        drop(transport);
        let outcome = call.payload().await.map_err(transport_error)?;
        match (receipt, outcome) {
            (None, None) => Ok(()),
            (Some(receipt), Some(bytes)) => {
                let operation = Uuid::from_slice(&bytes)
                    .map_err(|_| transport_error(NG_STATUS_INVALID_BUFFER))?;
                let _ = receipt.send(operation);
                Ok(())
            }
            _ => Err(transport_error(NG_STATUS_INVALID_BUFFER)),
        }
    }

    /// Reserve one actual host queue slot ahead of a timed native publication.
    pub async fn reserve(&self) -> NorthwardResult<NativeIngressReservation<'_>> {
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

    fn dispatch(&self, event: &NorthwardEvent, durable: bool) -> NorthwardResult<Call> {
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
                            flags: if durable {
                                NG_INGRESS_DURABLE_RECEIPT
                            } else {
                                0
                            },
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

    fn encode(&self, event: &NorthwardEvent) -> NorthwardResult<(Bytes, u64)> {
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
        let received = match event {
            NorthwardEvent::WritePoint(request) => Some(request.received_at),
            NorthwardEvent::CommandReceived(command) => Some(command.received_at),
            NorthwardEvent::RpcResponseReceived(_) => None,
        };
        let received_ns = match received {
            Some(received) => {
                // Read native elapsed time after the host sample so transport cannot renew it.
                let elapsed = Instant::now()
                    .checked_duration_since(received)
                    .ok_or_else(|| transport_error(NG_STATUS_INVALID_BUFFER))?;
                let age = u64::try_from(elapsed.as_nanos())
                    .map_err(|_| transport_error(NG_STATUS_INVALID_BUFFER))?;
                now.checked_sub(age)
                    .ok_or_else(|| transport_error(NG_STATUS_RESOURCE_RETIRED))?
            }
            None => now,
        };
        Ok((bytes, received_ns))
    }
}

/// An exclusive slot held in the original host queue.
pub struct NativeIngressReservation<'ingress> {
    ingress: &'ingress NativeNorthwardIngress,
    slot: HostObject,
}

impl NativeIngressReservation<'_> {
    /// Publish through the original slot without adding another queue wait.
    pub fn send(self, event: NorthwardEvent) -> NorthwardResult<()> {
        let timeout_ms = match &event {
            NorthwardEvent::WritePoint(request) => request.timeout_ms,
            NorthwardEvent::CommandReceived(command) => command.timeout_ms,
            NorthwardEvent::RpcResponseReceived(_) => None,
        };
        let (bytes, received_ns) = self.ingress.encode(&event)?;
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
        NG_STATUS_CONTROL_RECEIPT_MISSING => NorthwardError::ControlReceiptMissing,
        code => NorthwardError::RuntimeError {
            reason: format!("Native northward ingress returned status {code}"),
        },
    }
}
