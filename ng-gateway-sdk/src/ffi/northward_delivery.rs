//! Native ownership of one admitted northward delivery and its independent completion.

use super::{
    abi::{
        NgByteSlice, NgDeliveryFencing, NgDeliveryReceipt, NgNorthwardOperationRequest,
        NgOperationHandle, NG_DELIVERY_APPLIED_LOCALLY, NG_DELIVERY_BROKER_ACKNOWLEDGED,
        NG_DELIVERY_NOT_APPLICABLE, NG_DELIVERY_TRANSPORT_FLUSHED,
        NG_NORTHWARD_ENCODING_CANONICAL_BINARY, NG_STATUS_BUSY, NG_STATUS_CANCELLED,
        NG_STATUS_CONFIGURATION, NG_STATUS_DELIVERY_CAPACITY_INPUT,
        NG_STATUS_DELIVERY_CAPACITY_OTHER, NG_STATUS_DELIVERY_DISCONNECTED,
        NG_STATUS_DELIVERY_PAYLOAD, NG_STATUS_DELIVERY_TRANSIENT, NG_STATUS_DELIVERY_UNKNOWN,
        NG_STATUS_DELIVERY_UNSENT_TOO_LARGE, NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER,
        NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
    },
    northward_binary::{self, ValidatedBinaryFrame},
    northward_instance::Instance,
    operation::{self, AcknowledgementMode, Reply},
};
use crate::{
    admission::{ByteBudget, DataLease},
    allocation::{BackingOwner, PreparedShared, Shared},
    delivery::{
        output::Recorder, DeliveryConfirmation, DeliveryError, DeliveryFencing, DeliveryPayload,
        DeliveryReceipt, DeliveryRequest,
    },
    error::NorthwardError,
    northward::NorthwardData,
};
use ng_gateway_models::generation::{RepairGeneration, RouteGeneration, SessionGeneration};

use std::{
    io::ErrorKind as StdErrorKind,
    panic::{catch_unwind, AssertUnwindSafe},
    time::{Duration, Instant},
};
use uuid::Uuid;

fn decode_fencing(raw: NgDeliveryFencing) -> Result<DeliveryFencing, u32> {
    if raw.app_instance_id == 0 {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    let sink_session_generation =
        SessionGeneration::from_raw(raw.sink_session_generation).ok_or(NG_STATUS_INVALID_BUFFER)?;
    let route_generation =
        RouteGeneration::from_raw(raw.route_generation).ok_or(NG_STATUS_INVALID_BUFFER)?;
    let repair_generation =
        RepairGeneration::from_raw(raw.repair_generation).ok_or(NG_STATUS_INVALID_BUFFER)?;
    Ok(DeliveryFencing {
        app_instance_id: raw.app_instance_id,
        sink_session_generation,
        route_generation,
        repair_generation,
    })
}

/// # Safety
/// The original application's exact instance, time callback and input remain live through retain.
pub(super) unsafe fn deliver(
    instance: &Shared<Instance>,
    request: NgNorthwardOperationRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    let Some(remaining) = request.remaining_ns else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if request.payload_encoding != NG_NORTHWARD_ENCODING_CANONICAL_BINARY || request.reserved != 0 {
        return NG_STATUS_INVALID_BUFFER;
    }
    let fencing = match decode_fencing(request.fencing) {
        Ok(fencing) => fencing,
        Err(status) => return status,
    };
    let (Ok(max_payload_bytes), Ok(receiving_bytes), Ok(retained_bytes)) = (
        usize::try_from(request.max_payload_bytes),
        usize::try_from(request.receiving_bytes),
        usize::try_from(request.retained_bytes),
    ) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    let body = request.request.input.bytes;
    if body.data.is_null()
        || body.len == 0
        || body.len > request.max_payload_bytes
        || body.len > request.retained_bytes
        || request.retained_bytes > request.receiving_bytes
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    let record = request.record_output;
    let delivery_id = Uuid::from_bytes(request.delivery_id);
    let started = catch_unwind(AssertUnwindSafe(|| {
        let active = instance.clone();
        let original = instance.binding.budget();
        // SAFETY: This call's receiver and bytes share a live retained host context.
        unsafe {
            operation::start(
                instance.binding.handle(),
                original,
                request.request,
                output,
                AcknowledgementMode::Direct,
                move |input, cancel| async move {
                    if !active.lifecycle.active() {
                        return Reply::status(NG_STATUS_DELIVERY_DISCONNECTED);
                    }
                    // Sample locally first so callback latency can only shorten the deadline.
                    let sampled = Instant::now();
                    let mut remaining_ns = 0;
                    let status = remaining(input.context(), &mut remaining_ns);
                    if status != NG_STATUS_OK {
                        return Reply::status(status);
                    }
                    let Some(deadline) = sampled.checked_add(Duration::from_nanos(remaining_ns))
                    else {
                        return Reply::status(NG_STATUS_INVALID_BUFFER);
                    };
                    if Instant::now() >= deadline {
                        return Reply::status(NG_STATUS_EXPIRED);
                    }
                    let original = active.binding.budget();
                    let kind = match northward_binary::peek_kind(input.bytes()) {
                        Ok(kind) => kind,
                        Err(error) => {
                            return Reply::diagnostic(
                                NG_STATUS_DELIVERY_PAYLOAD,
                                original,
                                format_args!("{error}"),
                            );
                        }
                    };
                    let data = if kind.is_borrowed_hot_path() {
                        // Validate all bounds, enums, timestamps and UTF-8 in-place with 0 allocs.
                        let layout = match northward_binary::validate_slice(input.bytes()) {
                            Ok(layout) => layout,
                            Err(error) => {
                                return Reply::diagnostic(
                                    NG_STATUS_DELIVERY_PAYLOAD,
                                    original,
                                    format_args!("{error}"),
                                );
                            }
                        };
                        let Some(mut credit) = original.reserve(receiving_bytes) else {
                            return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                        };
                        let Ok(payload) = PreparedShared::<
                            BackingOwner<ValidatedBinaryFrame, Shared<DataLease>>,
                        >::try_new(original) else {
                            return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                        };
                        let mut frame_bytes = Vec::new();
                        if frame_bytes.try_reserve_exact(input.bytes().len()).is_err() {
                            return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                        }
                        frame_bytes.extend_from_slice(input.bytes());
                        let frame = ValidatedBinaryFrame::from_validated(
                            frame_bytes.into_boxed_slice(),
                            layout,
                        );
                        if !credit.shrink_to(retained_bytes) {
                            return Reply::status(NG_STATUS_INVALID_BUFFER);
                        }
                        let Ok(receiving) = Shared::try_new(original, || DataLease::from(credit))
                        else {
                            return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                        };
                        let Ok(owned) = payload.initialize(BackingOwner::new(frame, receiving))
                        else {
                            return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                        };
                        DeliveryPayload::received_frame(owned, cancel)
                    } else {
                        let Some(mut credit) = original.reserve(receiving_bytes) else {
                            return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                        };
                        let Ok(payload) = PreparedShared::<
                            BackingOwner<NorthwardData, Shared<DataLease>>,
                        >::try_new(original) else {
                            return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                        };
                        let mut owned_data =
                            match northward_binary::decode_control_or_alarm(input.bytes()) {
                                Ok(data) => data,
                                Err(error) => {
                                    return Reply::diagnostic(
                                        NG_STATUS_DELIVERY_PAYLOAD,
                                        original,
                                        format_args!("{error}"),
                                    );
                                }
                            };
                        if !credit.shrink_to(retained_bytes) {
                            return Reply::status(NG_STATUS_INVALID_BUFFER);
                        }
                        let Ok(receiving) = Shared::try_new(original, || DataLease::from(credit))
                        else {
                            return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                        };
                        if let NorthwardData::WritePointResponse(response) = &mut owned_data {
                            response.admit_receiving(receiving.clone());
                        }
                        let Ok(owned) =
                            payload.initialize(BackingOwner::new(owned_data, receiving))
                        else {
                            return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                        };
                        DeliveryPayload::received_owned(owned, cancel)
                    };
                    let evidence = record
                        .is_some()
                        .then(|| Recorder::new(original).ok())
                        .flatten();
                    let data = match evidence.as_ref() {
                        Some(log) => data.with_observer(log.clone()),
                        None => data,
                    };
                    let request = DeliveryRequest {
                        delivery_id,
                        fencing,
                        data,
                        deadline,
                        max_payload_bytes,
                    };
                    // The original deadline and cancellation authority travel
                    // with the queued request. Racing the mailbox reply here
                    // could discard a ticket already owned by the transport.
                    let pending = match active.plugin.submit_delivery(request).await {
                        Ok(pending) if pending.delivery_id == delivery_id => pending,
                        Ok(_) => return Reply::status(NG_STATUS_DELIVERY_UNKNOWN),
                        Err(error) => return admission_failure(error, original),
                    };
                    // Admission and the sole completion receiver share this
                    // pre-admitted operation. Once ownership transfers, neither
                    // caller cancellation nor its deadline can prove a non-send.
                    match pending.wait().await {
                        Ok(receipt) if receipt.delivery_id == delivery_id => {
                            if let Some(record) = record {
                                if let Some(log) = &evidence {
                                    let originals = log.drain();
                                    let mut gap = originals.gap;
                                    for frame in originals.frames {
                                        let bytes = NgByteSlice {
                                            data: frame.as_ptr(),
                                            len: frame.len() as u64,
                                        };
                                        if record(input.context(), bytes) != NG_STATUS_OK {
                                            gap = true;
                                            break;
                                        }
                                    }
                                    if gap {
                                        let _reported =
                                            record(input.context(), NgByteSlice::absent());
                                    }
                                } else {
                                    let _reported = record(input.context(), NgByteSlice::absent());
                                }
                            }
                            confirmed(receipt)
                        }
                        Ok(_) => Reply::status(NG_STATUS_DELIVERY_UNKNOWN),
                        Err(error) => completion_failure(error, original),
                    }
                },
            )
        }
    }));
    started.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

fn confirmed(receipt: DeliveryReceipt) -> Reply {
    let confirmation = match receipt.confirmation {
        DeliveryConfirmation::TransportFlushed => NG_DELIVERY_TRANSPORT_FLUSHED,
        DeliveryConfirmation::BrokerAcknowledged => NG_DELIVERY_BROKER_ACKNOWLEDGED,
        DeliveryConfirmation::AppliedLocally => NG_DELIVERY_APPLIED_LOCALLY,
        DeliveryConfirmation::NotApplicable => NG_DELIVERY_NOT_APPLICABLE,
    };
    Reply::delivery_receipt(
        NgDeliveryReceipt {
            delivery_id: *receipt.delivery_id.as_bytes(),
            confirmation,
        }
        .into(),
    )
}

fn capacity_status(kind: StdErrorKind) -> u32 {
    match kind {
        StdErrorKind::OutOfMemory => NG_STATUS_RESOURCE_LIMIT,
        StdErrorKind::InvalidInput => NG_STATUS_DELIVERY_CAPACITY_INPUT,
        _ => NG_STATUS_DELIVERY_CAPACITY_OTHER,
    }
}

fn admission_failure(error: NorthwardError, original: &ByteBudget) -> Reply {
    let status = match error {
        NorthwardError::DeliveryOutcomeUnknown => return Reply::status(NG_STATUS_DELIVERY_UNKNOWN),
        NorthwardError::DeliveryCancelled => return Reply::status(NG_STATUS_CANCELLED),
        NorthwardError::UnsentPayloadTooLarge => {
            return Reply::status(NG_STATUS_DELIVERY_UNSENT_TOO_LARGE)
        }
        NorthwardError::MemoryAdmission { kind } => return Reply::status(capacity_status(kind)),
        NorthwardError::NotConnected => return Reply::status(NG_STATUS_DELIVERY_DISCONNECTED),
        NorthwardError::Timeout { .. } => return Reply::status(NG_STATUS_EXPIRED),
        NorthwardError::QueueFull => return Reply::status(NG_STATUS_BUSY),
        NorthwardError::ConfigurationError { .. }
        | NorthwardError::OperationNotSupported { .. }
        | NorthwardError::AuthenticationFailed { .. } => NG_STATUS_CONFIGURATION,
        NorthwardError::SerializationError { .. }
        | NorthwardError::InvalidMessageFormat { .. }
        | NorthwardError::ValidationFailed { .. } => NG_STATUS_DELIVERY_PAYLOAD,
        _ => NG_STATUS_DELIVERY_TRANSIENT,
    };
    Reply::diagnostic(status, original, format_args!("{error}"))
}

fn completion_failure(error: DeliveryError, original: &ByteBudget) -> Reply {
    let (status, diagnostic) = match error {
        DeliveryError::UnsentPayloadTooLarge => {
            return Reply::status(NG_STATUS_DELIVERY_UNSENT_TOO_LARGE)
        }
        DeliveryError::ReceivingCapacity { kind } => return Reply::status(capacity_status(kind)),
        DeliveryError::Disconnected => return Reply::status(NG_STATUS_DELIVERY_DISCONNECTED),
        DeliveryError::TimedOut => return Reply::status(NG_STATUS_EXPIRED),
        DeliveryError::Cancelled => return Reply::status(NG_STATUS_CANCELLED),
        DeliveryError::OutcomeUnknown => return Reply::status(NG_STATUS_DELIVERY_UNKNOWN),
        DeliveryError::Transient(detail) => (NG_STATUS_DELIVERY_TRANSIENT, detail),
        DeliveryError::PayloadRejected(detail) => (NG_STATUS_DELIVERY_PAYLOAD, detail),
        DeliveryError::ConfigurationRejected(detail) => (NG_STATUS_CONFIGURATION, detail),
    };
    Reply::diagnostic(status, original, format_args!("{diagnostic}"))
}
