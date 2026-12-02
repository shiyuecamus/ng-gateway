use crate::{config::OpcuaServerPluginConfig, node_cache::NodeCache};
use chrono::{DateTime as ChronoDateTime, Utc};
use ng_gateway_error::control::WritePointErrorKind;
use ng_gateway_models::value::{data_type::DataType, NGValue};
use ng_gateway_sdk::{
    admission::DataLease,
    allocation::{BackingOwner, Shared},
    delivery::DeliveryPayload,
    error::{NorthwardError, NorthwardResult},
    northward::{
        event_ingress::NorthwardEventSender,
        model::{PointMeta, WritePoint, WritePointResult},
        runtime_api::NorthwardRuntimeApi,
        NorthwardData, NorthwardEvent,
    },
};
use opcua_types::{NodeId, StatusCode, Variant};
use std::{
    collections::HashMap,
    fmt, io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::oneshot,
    time::{sleep_until, Instant as TokioInstant},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};
use uuid::Uuid;

/// A native reply-derived diagnostic keeps its original receipt through final status mapping.
/// Local failures before a host reply retain their existing independent admission boundary.
pub(crate) struct WriteDispatchFailure {
    /// The original error class and message retire before their receiving responsibility.
    cause: NorthwardError,
    /// Protocol status derived from the original error category.
    status: StatusCode,
    /// Retain the original host receipt through the final service response.
    _receiving: Option<Shared<DataLease>>,
}
impl From<NorthwardError> for WriteDispatchFailure {
    fn from(cause: NorthwardError) -> Self {
        let status = match &cause {
            NorthwardError::NotFound { .. } => StatusCode::BadNodeIdUnknown,
            NorthwardError::NotConnected => StatusCode::BadNotConnected,
            NorthwardError::Timeout { .. } => StatusCode::BadTimeout,
            NorthwardError::ResourceExhausted { .. } => StatusCode::BadResourceUnavailable,
            NorthwardError::MemoryAdmission { kind } if *kind == io::ErrorKind::OutOfMemory => {
                StatusCode::BadResourceUnavailable
            }
            NorthwardError::ValidationFailed { .. } => StatusCode::BadInvalidArgument,
            _ => StatusCode::BadInternalError,
        };
        Self {
            cause,
            status,
            _receiving: None,
        }
    }
}
impl AsRef<NorthwardError> for WriteDispatchFailure {
    fn as_ref(&self) -> &NorthwardError {
        &self.cause
    }
}
impl fmt::Debug for WriteDispatchFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.cause, formatter)
    }
}
impl fmt::Display for WriteDispatchFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.cause, formatter)
    }
}
impl std::error::Error for WriteDispatchFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}
impl WriteDispatchFailure {
    /// Preserve the status category while receiving the diagnostic in its original domain.
    fn formatted(
        receiving: &Shared<DataLease>,
        status: StatusCode,
        arguments: fmt::Arguments<'_>,
        make: impl FnOnce(String) -> NorthwardError,
    ) -> Self {
        let (cause, status) = match receiving.format(arguments) {
            Ok(text) => (make(text), status),
            Err(error) => (
                NorthwardError::MemoryAdmission { kind: error.kind() },
                StatusCode::BadResourceUnavailable,
            ),
        };
        Self {
            cause,
            status,
            _receiving: Some(receiving.clone()),
        }
    }

    /// Map each typed host rejection once, independently of its diagnostic message.
    fn rejected(
        receiving: &Shared<DataLease>,
        kind: WritePointErrorKind,
        message: &str,
        point_id: i32,
        device_id: i32,
    ) -> Self {
        match kind {
            WritePointErrorKind::NotFound => Self::formatted(
                receiving,
                StatusCode::BadNodeIdUnknown,
                format_args!("point:{point_id}"),
                |entity| NorthwardError::NotFound { entity },
            ),
            WritePointErrorKind::NotWritable
            | WritePointErrorKind::AccessDenied
            | WritePointErrorKind::TypeMismatch
            | WritePointErrorKind::OutOfRange
            | WritePointErrorKind::InvalidState
            | WritePointErrorKind::InvalidRequest => {
                let status = match kind {
                    WritePointErrorKind::NotWritable => StatusCode::BadNotWritable,
                    WritePointErrorKind::AccessDenied => StatusCode::BadUserAccessDenied,
                    WritePointErrorKind::TypeMismatch => StatusCode::BadTypeMismatch,
                    WritePointErrorKind::OutOfRange => StatusCode::BadOutOfRange,
                    WritePointErrorKind::InvalidState => StatusCode::BadInvalidState,
                    _ => StatusCode::BadInvalidArgument,
                };
                Self::formatted(receiving, status, format_args!("{message}"), |reason| {
                    NorthwardError::ValidationFailed { reason }
                })
            }
            WritePointErrorKind::NotConnected => Self {
                cause: NorthwardError::NotConnected,
                status: StatusCode::BadNotConnected,
                _receiving: Some(receiving.clone()),
            },
            WritePointErrorKind::ResourceExhausted => Self::formatted(
                receiving,
                StatusCode::BadResourceUnavailable,
                format_args!("{message}"),
                |resource| NorthwardError::ResourceExhausted { resource },
            ),
            WritePointErrorKind::QueueTimeout => Self::formatted(
                receiving,
                StatusCode::BadTimeout,
                format_args!("{message}"),
                |operation| NorthwardError::Timeout {
                    timeout_ms: 0,
                    operation,
                },
            ),
            WritePointErrorKind::DriverError => Self::formatted(
                receiving,
                StatusCode::BadInternalError,
                format_args!("driver error (device {device_id}): {message}"),
                |reason| NorthwardError::GatewayError { reason },
            ),
        }
    }

    /// Return a previously classified status without rendering or allocating.
    pub(crate) fn status_code(&self) -> StatusCode {
        self.status
    }
}

/// One native batch's immutable original authority, carried into the SDK host intent.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WriteTiming {
    /// Actual native receipt, never a replacement bridge/queue-entry timestamp.
    pub received_at: Instant,
    /// Original absolute native deadline before any host clamp.
    pub deadline: Instant,
}

/// A retained host request owns both its reply and its value-byte reservation.
struct PendingWrite {
    point_id: i32,
    device_id: i32,
    value_bytes: usize,
    reply: oneshot::Sender<DeliveryPayload>,
}

#[derive(Default)]
struct PendingWrites {
    requests: HashMap<String, PendingWrite>,
    value_bytes: usize,
}

impl PendingWrites {
    fn remove(&mut self, id: &str) -> Option<PendingWrite> {
        let request = self.requests.remove(id)?;
        self.value_bytes -= request.value_bytes;
        Some(request)
    }
}

/// Before queue admission, cancellation releases everything synchronously. After admission,
/// the host owns the intent: its response releases the budget even if the client went away.
struct PendingRegistration {
    pending: Arc<Mutex<PendingWrites>>,
    request_id: String,
    submitted: bool,
}
impl Drop for PendingRegistration {
    fn drop(&mut self) {
        if !self.submitted {
            match self.pending.lock() {
                Ok(mut pending) => {
                    pending.remove(&self.request_id);
                }
                Err(error) => error!(%error, "OPC UA pending write owner is poisoned"),
            }
        }
    }
}

/// Connector-owned bridge. All listener attempts share one count and byte budget.
#[derive(Clone)]
pub struct WriteDispatcher {
    config: Arc<OpcuaServerPluginConfig>,
    runtime: Arc<dyn NorthwardRuntimeApi>,
    node_cache: Arc<NodeCache>,
    events_tx: NorthwardEventSender,
    pending: Arc<Mutex<PendingWrites>>,
}

impl WriteDispatcher {
    pub fn new(
        config: Arc<OpcuaServerPluginConfig>,
        runtime: Arc<dyn NorthwardRuntimeApi>,
        node_cache: Arc<NodeCache>,
        events_tx: NorthwardEventSender,
    ) -> NorthwardResult<Self> {
        config.validate_resource_limits()?;
        Ok(Self {
            config,
            runtime,
            node_cache,
            events_tx,
            pending: Arc::new(Mutex::new(PendingWrites::default())),
        })
    }

    /// A batch supplies one original entry time; neither queueing nor later nodes renew it.
    pub(crate) async fn dispatch_write(
        &self,
        incarnation: Uuid,
        node_id: &NodeId,
        value: &Variant,
        timing: WriteTiming,
        cancel: &CancellationToken,
    ) -> Result<StatusCode, WriteDispatchFailure> {
        let received_at = timing.received_at;
        let host_deadline = received_at
            .checked_add(Duration::from_millis(self.config.write_timeout_ms))
            .ok_or_else(|| NorthwardError::ConfigurationError {
                message: "Write deadline overflow".into(),
            })?;
        let deadline = timing.deadline.min(host_deadline);
        self.check_admission_time(deadline, cancel)?;
        let authority = deadline
            .checked_duration_since(received_at)
            .ok_or_else(|| self.timeout_error())?;
        let timeout_ms = u64::try_from(authority.as_millis()).map_err(|_| {
            NorthwardError::ConfigurationError {
                message: "Native write authority exceeds host timeout domain".into(),
            }
        })?;
        if received_at > Instant::now()
            || timeout_ms == 0
            || Duration::from_millis(timeout_ms) != authority
        {
            return Err(NorthwardError::ConfigurationError {
                message:"Native write receipt/deadline cannot be represented exactly by host control authority".into(),
            }.into());
        }
        let binding = self
            .node_cache
            .binding_for_node(incarnation, node_id)
            .ok_or_else(|| NorthwardError::NotFound {
                entity: format!("node_id:{node_id}"),
            })?;
        let point_id = binding.point_id;
        let meta =
            self.runtime
                .get_point_meta(point_id)?
                .ok_or_else(|| NorthwardError::NotFound {
                    entity: format!("point:{point_id}"),
                })?;
        if !meta.writable() {
            return Ok(StatusCode::BadNotWritable);
        }
        if &binding.meta != meta.as_ref() {
            // The old model remains readable, but cannot authorize a new-definition write.
            return Ok(StatusCode::BadInvalidState);
        }
        let value_bytes = match value {
            Variant::String(value) => value.as_ref().len(),
            Variant::ByteString(value) => value.as_ref().len(),
            _ => 16,
        };
        if value_bytes > self.config.write_max_value_bytes {
            return Err(NorthwardError::ResourceExhausted {
                resource: "OPC UA write value bytes".into(),
            }
            .into());
        }
        let request_id = Uuid::new_v4().to_string();
        let (reply, wait) = oneshot::channel();
        {
            let mut pending = self.pending.lock().map_err(owner_error)?;
            let next = pending
                .value_bytes
                .checked_add(value_bytes)
                .filter(|next| *next <= self.config.write_max_pending_value_bytes);
            if pending.requests.len() >= self.config.write_max_pending || next.is_none() {
                return Err(NorthwardError::ResourceExhausted {
                    resource: "OPC UA outstanding host write count or value bytes".into(),
                }
                .into());
            }
            if pending.requests.contains_key(&request_id) {
                return Err(NorthwardError::GatewayError {
                    reason: "Duplicate generated write identity".into(),
                }
                .into());
            }
            pending.requests.insert(
                request_id.clone(),
                PendingWrite {
                    point_id,
                    device_id: meta.device_id,
                    value_bytes,
                    reply,
                },
            );
            pending.value_bytes += value_bytes;
        }
        let mut registration = PendingRegistration {
            pending: Arc::clone(&self.pending),
            request_id: request_id.clone(),
            submitted: false,
        };
        // Admission precedes allocation/copying of the incoming value.
        let value = variant_to_value(meta.as_ref(), value)?;
        let request = WritePoint {
            received_at,
            request_id,
            // Standard Write supplies no cross-call business identity.
            idempotency_key: Uuid::new_v4().to_string(),
            point_id,
            value,
            timestamp: Utc::now(),
            timeout_ms: Some(timeout_ms),
        };
        let deadline = TokioInstant::from_std(deadline);
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(NorthwardError::NotConnected.into()),
            _ = sleep_until(deadline) => return Err(self.timeout_error().into()),
            result = self.events_tx.reserve() => result?,
        };
        self.check_admission_time(deadline.into_std(), cancel)?;
        // There is no suspension point between transferring the request and its reservation.
        permit.send(NorthwardEvent::WritePoint(request))?;
        registration.submitted = true;
        let response = tokio::select! {
            biased;
            response = wait => response.map_err(|_| NorthwardError::GatewayError { reason: "Host write response owner closed".into() })?,
            _ = cancel.cancelled() => return Err(NorthwardError::NotConnected.into()),
            _ = sleep_until(deadline) => return Err(self.timeout_error().into()),
        };
        let NorthwardData::WritePointResponse(response) = response.as_ref() else {
            return Err(NorthwardError::MemoryAdmission {
                kind: io::ErrorKind::InvalidInput,
            }
            .into());
        };
        let receiving = response
            .receiving()
            .ok_or(NorthwardError::MemoryAdmission {
                kind: io::ErrorKind::InvalidInput,
            })?;
        match &response.result {
            WritePointResult::Operation { receipt } => match receipt.state {
                ng_gateway_models::control::state::ControlOperationState::ServiceAccepted => {
                    Ok(StatusCode::GoodCompletesAsynchronously)
                }
                ng_gateway_models::control::state::ControlOperationState::ProtocolSucceeded => {
                    Ok(StatusCode::Good)
                }
                state => Err(WriteDispatchFailure::formatted(
                    receiving,
                    match state {
                        ng_gateway_models::control::state::ControlOperationState::Expired => {
                            StatusCode::BadTimeout
                        }
                        ng_gateway_models::control::state::ControlOperationState::Indeterminate => {
                            StatusCode::BadCommunicationError
                        }
                        _ => StatusCode::BadInternalError,
                    },
                    format_args!(
                        "Control operation {} is {:?}: {}",
                        receipt.operation_id, receipt.state, receipt.reason
                    ),
                    |reason| NorthwardError::GatewayError { reason },
                )),
            },
            WritePointResult::Rejected { error } => Err(WriteDispatchFailure::rejected(
                receiving,
                error.kind,
                &error.message,
                response.point_id,
                response.device_id,
            )),
        }
    }

    fn check_admission_time(
        &self,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> NorthwardResult<()> {
        if cancel.is_cancelled() || self.events_tx.is_closed() {
            return Err(NorthwardError::NotConnected);
        }
        if Instant::now() >= deadline {
            return Err(self.timeout_error());
        }
        Ok(())
    }

    fn timeout_error(&self) -> NorthwardError {
        NorthwardError::Timeout {
            timeout_ms: self.config.write_timeout_ms,
            operation: "opcua write; admitted host intent remains independently queryable".into(),
        }
    }

    /// Late responses release the exact retained request, including after client cancellation.
    pub fn on_write_point_response(&self, data: DeliveryPayload) -> NorthwardResult<()> {
        let NorthwardData::WritePointResponse(response) = data.as_ref() else {
            return Err(NorthwardError::MemoryAdmission {
                kind: io::ErrorKind::InvalidInput,
            });
        };
        let receiving = response
            .receiving()
            .ok_or(NorthwardError::MemoryAdmission {
                kind: io::ErrorKind::InvalidInput,
            })?;
        let received_error = |message: &str| match receiving.format(format_args!("{message}")) {
            Ok(message) => {
                NorthwardError::ReceivedGatewayError(BackingOwner::new(message, receiving.clone()))
            }
            Err(error) => NorthwardError::MemoryAdmission { kind: error.kind() },
        };
        let pending = {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| received_error("OPC UA pending write owner is poisoned"))?;
            if let Some(request) = pending.requests.get(&response.request_id) {
                let unresolved_rejection = response.device_id == 0
                    && matches!(response.result, WritePointResult::Rejected { .. });
                if request.point_id != response.point_id
                    || (request.device_id != response.device_id && !unresolved_rejection)
                {
                    return Err(received_error(
                        "Write response target differs from the admitted request",
                    ));
                }
            }
            pending.remove(&response.request_id)
        };
        if let Some(pending) = pending {
            if pending.reply.send(data).is_err() {
                debug!("Host write evidence retained after OPC UA caller stopped waiting");
            }
        }
        Ok(())
    }
}

fn owner_error<T>(_: std::sync::PoisonError<T>) -> NorthwardError {
    NorthwardError::GatewayError {
        reason: "OPC UA pending write owner is poisoned".into(),
    }
}

fn variant_to_value(meta: &PointMeta, v: &Variant) -> Result<NGValue, WriteDispatchFailure> {
    let type_mismatch = || WriteDispatchFailure {
        cause: NorthwardError::ValidationFailed {
            reason: format!("type mismatch: expected {:?}", meta.logical_data_type()),
        },
        status: StatusCode::BadTypeMismatch,
        _receiving: None,
    };
    let out_of_range = || WriteDispatchFailure {
        cause: NorthwardError::ValidationFailed {
            reason: "non-finite OPC UA write value".into(),
        },
        status: StatusCode::BadOutOfRange,
        _receiving: None,
    };

    Ok(match meta.logical_data_type() {
        DataType::Boolean => match v {
            Variant::Boolean(b) => NGValue::Boolean(*b),
            _ => return Err(type_mismatch()),
        },
        DataType::Int8 => match v {
            Variant::SByte(x) => NGValue::Int8(*x),
            _ => return Err(type_mismatch()),
        },
        DataType::UInt8 => match v {
            Variant::Byte(x) => NGValue::UInt8(*x),
            _ => return Err(type_mismatch()),
        },
        DataType::Int16 => match v {
            Variant::Int16(x) => NGValue::Int16(*x),
            _ => return Err(type_mismatch()),
        },
        DataType::UInt16 => match v {
            Variant::UInt16(x) => NGValue::UInt16(*x),
            _ => return Err(type_mismatch()),
        },
        DataType::Int32 => match v {
            Variant::Int32(x) => NGValue::Int32(*x),
            _ => return Err(type_mismatch()),
        },
        DataType::UInt32 => match v {
            Variant::UInt32(x) => NGValue::UInt32(*x),
            _ => return Err(type_mismatch()),
        },
        DataType::Int64 => match v {
            Variant::Int64(x) => NGValue::Int64(*x),
            _ => return Err(type_mismatch()),
        },
        DataType::Int128 => match v {
            Variant::String(x) => NGValue::try_from_json_scalar(
                DataType::Int128,
                &serde_json::Value::String(x.to_string()),
            )
            .ok_or_else(type_mismatch)?,
            _ => return Err(type_mismatch()),
        },
        DataType::UInt64 => match v {
            Variant::UInt64(x) => NGValue::UInt64(*x),
            _ => return Err(type_mismatch()),
        },
        DataType::Float32 => match v {
            Variant::Float(x) if x.is_finite() => NGValue::Float32(*x),
            Variant::Float(_) => return Err(out_of_range()),
            _ => return Err(type_mismatch()),
        },
        DataType::Float64 => match v {
            Variant::Double(x) if x.is_finite() => NGValue::Float64(*x),
            Variant::Double(_) => return Err(out_of_range()),
            _ => return Err(type_mismatch()),
        },
        DataType::String => match v {
            Variant::String(s) => NGValue::String(Arc::<str>::from(s.to_string())),
            _ => return Err(type_mismatch()),
        },
        DataType::Binary => match v {
            Variant::ByteString(bs) => NGValue::Binary(
                ng_gateway_models::value::binary::BinaryValue::from(bs.as_ref()),
            ),
            _ => return Err(type_mismatch()),
        },
        DataType::Timestamp => match v {
            Variant::DateTime(dt) => {
                let utc: ChronoDateTime<Utc> = ChronoDateTime::<Utc>::from(**dt);
                let ms = utc.timestamp_millis();
                NGValue::Timestamp(ms)
            }
            _ => return Err(type_mismatch()),
        },
    })
}

#[cfg(test)]
#[path = "../../tests/unit/write_dispatch/tests/mod.rs"]
mod tests;
