use crate::{config::OpcuaServerPluginConfig, node_cache::NodeCache};
use chrono::{DateTime as ChronoDateTime, Utc};
use ng_gateway_runtime::{
    admission::DataLease,
    allocation::{BackingOwner, Shared},
};
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    northward::{
        model::{PointMeta, WritePoint, WritePointErrorKind, WritePointResult},
        runtime_api::NorthwardRuntimeApi,
        NorthwardData, NorthwardEvent, NorthwardIngress,
    },
    southward::types::DataType,
    value::NGValue,
};
use opcua_types::{NodeId, StatusCode, Variant};
use std::{
    collections::HashMap,
    fmt, io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot},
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
    reply: oneshot::Sender<Arc<NorthwardData>>,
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
    events_tx: mpsc::Sender<NorthwardIngress>,
    pending: Arc<Mutex<PendingWrites>>,
}

impl WriteDispatcher {
    pub fn new(
        config: Arc<OpcuaServerPluginConfig>,
        runtime: Arc<dyn NorthwardRuntimeApi>,
        node_cache: Arc<NodeCache>,
        events_tx: mpsc::Sender<NorthwardIngress>,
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
                .get_point_meta(point_id)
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
            result = self.events_tx.reserve() => result.map_err(|_| NorthwardError::NotConnected)?,
        };
        self.check_admission_time(deadline.into_std(), cancel)?;
        // There is no suspension point between transferring the request and its reservation.
        registration.submitted = true;
        permit.send(NorthwardEvent::WritePoint(request).into());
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
                ng_gateway_sdk::control_operation::ControlOperationState::ServiceAccepted => {
                    Ok(StatusCode::GoodCompletesAsynchronously)
                }
                ng_gateway_sdk::control_operation::ControlOperationState::ProtocolSucceeded => {
                    Ok(StatusCode::Good)
                }
                state => Err(WriteDispatchFailure::formatted(
                    receiving,
                    match state {
                        ng_gateway_sdk::control_operation::ControlOperationState::Expired => {
                            StatusCode::BadTimeout
                        }
                        ng_gateway_sdk::control_operation::ControlOperationState::Indeterminate => {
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
    pub fn on_write_point_response(&self, data: Arc<NorthwardData>) -> NorthwardResult<()> {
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
                ng_gateway_sdk::value::binary::BinaryValue::from(bs.as_ref()),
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
mod tests {
    use super::*;

    #[path = "../../../tests/unit/write_dispatch/tests/reply_receiving.rs"]
    mod reply_receiving_tests;
    use ng_gateway_sdk::{
        control_operation::{ControlOperationState, ControlReceipt},
        northward::{
            model::{WritePointError, WritePointResponse, WritePointResponseTarget},
            runtime_api::ScopeChange,
        },
        southward::{
            types::{AccessMode, DataPointType},
            RuntimeDelta,
        },
        transform::Transform,
    };
    use std::{
        future::{poll_fn, Future},
        pin::Pin,
        task::Poll,
    };
    use tokio::sync::broadcast;

    struct Runtime(Arc<PointMeta>);
    #[async_trait::async_trait]
    impl NorthwardRuntimeApi for Runtime {
        fn get_point_meta(&self, id: i32) -> Option<Arc<PointMeta>> {
            (id == self.0.point_id).then(|| Arc::clone(&self.0))
        }
        fn get_point_meta_by_path(&self, _: &str, _: &str, _: &str) -> Option<Arc<PointMeta>> {
            None
        }
        fn subscribe_runtime_delta(&self) -> broadcast::Receiver<RuntimeDelta> {
            broadcast::channel(1).1
        }
        fn list_point_meta(&self) -> Vec<Arc<PointMeta>> {
            vec![Arc::clone(&self.0)]
        }
        fn subscribe_scope_changes(&self) -> broadcast::Receiver<ScopeChange> {
            broadcast::channel(1).1
        }
    }

    fn fixture(
        kind: DataType,
        count: usize,
        bytes: usize,
        transform: Transform,
    ) -> NorthwardResult<(
        WriteDispatcher,
        mpsc::Receiver<NorthwardIngress>,
        NodeId,
        Uuid,
    )> {
        let config = Arc::new(OpcuaServerPluginConfig {
            write_max_pending: count,
            write_max_value_bytes: bytes,
            write_max_pending_value_bytes: bytes,
            ..Default::default()
        });
        let meta = Arc::new(PointMeta {
            point_id: 7,
            device_id: 3,
            channel_id: 1,
            channel_name: "channel".into(),
            device_name: "device".into(),
            point_name: "point".into(),
            point_key: "value".into(),
            data_type: kind,
            point_type: DataPointType::Telemetry,
            access_mode: AccessMode::ReadWrite,
            unit: None,
            min_value: None,
            max_value: None,
            transform,
            description: None,
        });
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(1024 * 1024).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let cache = Arc::new(NodeCache::new(&budget));
        let incarnation = Uuid::new_v4();
        cache.begin_attempt(incarnation);
        let node = NodeId::new(2, "value");
        let admitted = opcua_types::admission::Decoded::cloned(
            &node,
            opcua_types::admission::DecodeScope::new(&budget),
        )
        .map_err(|error| NorthwardError::ValidationFailed {
            reason: error.to_string(),
        })?;
        cache
            .materialize(incarnation, meta.as_ref(), admitted, |_, _| Ok(()))
            .map_err(|error| NorthwardError::ValidationFailed {
                reason: error.to_string(),
            })?;
        let (sender, receiver) = mpsc::channel(1);
        let dispatcher = WriteDispatcher::new(config, Arc::new(Runtime(meta)), cache, sender)?;
        Ok((dispatcher, receiver, node, incarnation))
    }

    #[tokio::test]
    async fn logical_variant_enters_host_control_without_applying_inverse_transform(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (dispatcher, mut receiver, node, incarnation) = fixture(
            DataType::Float32,
            1,
            32,
            Transform {
                transform_data_type: Some(DataType::Float64),
                transform_scale: Some(2.0),
                ..Default::default()
            },
        )?;
        let cancel = CancellationToken::new();
        let value = Variant::Double(12.5);
        let mut first = Box::pin(dispatcher.dispatch_write(
            incarnation,
            &node,
            &value,
            {
                let received_at = Instant::now();
                WriteTiming {
                    received_at,
                    deadline: received_at
                        .checked_add(Duration::from_secs(30))
                        .ok_or_else(|| NorthwardError::ConfigurationError {
                            message: "Test service deadline overflow".into(),
                        })?,
                }
            },
            &cancel,
        ));
        assert_waiting(first.as_mut()).await;
        let intent = request(&mut receiver)?;
        assert_eq!(intent.value, NGValue::Float64(12.5));
        dispatcher.on_write_point_response(Arc::new(NorthwardData::WritePointResponse(
            response(
                dispatcher.node_cache.allocation_budget(),
                intent,
                ControlOperationState::ProtocolSucceeded,
            ),
        )))?;
        assert_eq!(first.await?, StatusCode::Good);
        Ok(())
    }

    async fn assert_waiting<F: Future>(mut future: Pin<&mut F>) {
        poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn uncommitted_runtime_definition_cannot_enqueue_a_host_write(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut dispatcher, mut receiver, node, incarnation) =
            fixture(DataType::Boolean, 1, 16, Transform::default())?;
        let original = dispatcher.runtime.get_point_meta(7).expect("fixture point");
        let mut replacement = original.as_ref().clone();
        replacement.point_name = "not committed to the native model".into();
        dispatcher.runtime = Arc::new(Runtime(Arc::new(replacement)));
        assert_eq!(
            dispatcher
                .dispatch_write(
                    incarnation,
                    &node,
                    &Variant::Boolean(true),
                    {
                        let received_at = Instant::now();
                        WriteTiming {
                            received_at,
                            deadline: received_at
                                .checked_add(Duration::from_secs(30))
                                .ok_or_else(|| NorthwardError::ConfigurationError {
                                    message: "Test service deadline overflow".into(),
                                })?,
                        }
                    },
                    &CancellationToken::new()
                )
                .await?,
            StatusCode::BadInvalidState
        );
        assert!(receiver.try_recv().is_err());
        assert!(dispatcher
            .pending
            .lock()
            .map_err(owner_error)?
            .requests
            .is_empty());
        Ok(())
    }

    /// Construct an actually admitted native host reply in this fixture's existing domain.
    fn response(
        original: &ng_gateway_runtime::admission::ByteBudget,
        request: WritePoint,
        state: ControlOperationState,
    ) -> WritePointResponse {
        let receiving = response_credit(original, &request.request_id, ["device", "value"]);
        let reason = receiving
            .format(format_args!("test host evidence"))
            .expect("fixture diagnostic admission");
        WritePointResponse::operation(
            WritePointResponseTarget {
                request_id: request.request_id,
                point_id: request.point_id,
                device_id: 3,
                device_name: "device".into(),
                point_key: "value".into(),
            },
            ControlReceipt {
                operation_id: Uuid::new_v4(),
                state,
                phase: None,
                reason,
                evidence: None,
            },
            Utc::now(),
            receiving,
        )
    }

    /// Receive existing correlation text and admit both label Arcs plus the final data Arc.
    fn response_credit(
        original: &ng_gateway_runtime::admission::ByteBudget,
        request_id: &String,
        labels: [&str; 2],
    ) -> Shared<DataLease> {
        let receiving = Shared::try_new(original, || {
            DataLease::from(ng_gateway_runtime::admission::ByteLease::new(
                original.clone(),
            ))
        })
        .expect("fixture response receipt admission");
        let mut bytes = request_id.capacity();
        for label in labels {
            let layout = std::alloc::Layout::new::<[usize; 2]>()
                .extend(std::alloc::Layout::array::<u8>(label.len()).expect("fixture label layout"))
                .expect("fixture Arc layout")
                .0
                .pad_to_align();
            bytes = bytes
                .checked_add(layout.size())
                .expect("fixture label bytes");
        }
        let layout = std::alloc::Layout::new::<[usize; 2]>()
            .extend(std::alloc::Layout::new::<NorthwardData>())
            .expect("fixture data Arc layout")
            .0
            .pad_to_align();
        receiving
            .grow(
                bytes
                    .checked_add(layout.size())
                    .expect("fixture response bytes"),
            )
            .expect("fixture response data admission");
        receiving
    }

    fn request(receiver: &mut mpsc::Receiver<NorthwardIngress>) -> NorthwardResult<WritePoint> {
        match receiver.try_recv().map(|ingress| ingress.into_parts().0) {
            Ok(NorthwardEvent::WritePoint(request)) => Ok(request),
            other => Err(NorthwardError::GatewayError {
                reason: format!("expected admitted write, got {other:?}"),
            }),
        }
    }

    #[tokio::test]
    async fn cancelling_before_queue_admission_releases_count_and_bytes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (dispatcher, mut receiver, node, incarnation) =
            fixture(DataType::Boolean, 2, 32, Transform::default())?;
        let cancel = CancellationToken::new();
        let value = Variant::Boolean(true);
        let mut first = Box::pin(dispatcher.dispatch_write(
            incarnation,
            &node,
            &value,
            {
                let received_at = Instant::now();
                WriteTiming {
                    received_at,
                    deadline: received_at
                        .checked_add(Duration::from_secs(30))
                        .ok_or_else(|| NorthwardError::ConfigurationError {
                            message: "Test service deadline overflow".into(),
                        })?,
                }
            },
            &cancel,
        ));
        assert_waiting(first.as_mut()).await;
        let mut blocked = Box::pin(dispatcher.dispatch_write(
            incarnation,
            &node,
            &value,
            {
                let received_at = Instant::now();
                WriteTiming {
                    received_at,
                    deadline: received_at
                        .checked_add(Duration::from_secs(30))
                        .ok_or_else(|| NorthwardError::ConfigurationError {
                            message: "Test service deadline overflow".into(),
                        })?,
                }
            },
            &cancel,
        ));
        assert_waiting(blocked.as_mut()).await;
        assert_eq!(
            dispatcher
                .pending
                .lock()
                .map_err(owner_error)?
                .requests
                .len(),
            2
        );
        drop(blocked);
        assert_eq!(
            dispatcher
                .pending
                .lock()
                .map_err(owner_error)?
                .requests
                .len(),
            1
        );
        assert_eq!(
            dispatcher.pending.lock().map_err(owner_error)?.value_bytes,
            16
        );
        dispatcher.on_write_point_response(Arc::new(NorthwardData::WritePointResponse(
            response(
                dispatcher.node_cache.allocation_budget(),
                request(&mut receiver)?,
                ControlOperationState::ServiceAccepted,
            ),
        )))?;
        assert_eq!(first.await?, StatusCode::GoodCompletesAsynchronously);
        assert!(receiver.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn admitted_caller_cancellation_retains_bounded_host_ownership_until_late_response(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (dispatcher, mut receiver, node, incarnation) =
            fixture(DataType::Boolean, 1, 16, Transform::default())?;
        let cancel = CancellationToken::new();
        let value = Variant::Boolean(true);
        let received = Instant::now();
        let mut first = Box::pin(
            dispatcher.dispatch_write(
                incarnation,
                &node,
                &value,
                WriteTiming {
                    received_at: received,
                    deadline: (received)
                        .checked_add(Duration::from_secs(30))
                        .ok_or_else(|| NorthwardError::ConfigurationError {
                            message: "Test service deadline overflow".into(),
                        })?,
                },
                &cancel,
            ),
        );
        assert_waiting(first.as_mut()).await;
        let admitted = request(&mut receiver)?;
        assert_eq!(admitted.received_at, received);
        assert_ne!(admitted.request_id, admitted.idempotency_key);
        drop(first);
        assert!(matches!(
            dispatcher
                .dispatch_write(
                    incarnation,
                    &node,
                    &value,
                    {
                        let received_at = Instant::now();
                        WriteTiming {
                            received_at,
                            deadline: received_at
                                .checked_add(Duration::from_secs(30))
                                .ok_or_else(|| NorthwardError::ConfigurationError {
                                    message: "Test service deadline overflow".into(),
                                })?,
                        }
                    },
                    &cancel
                )
                .await,
            Err(WriteDispatchFailure {
                cause: NorthwardError::ResourceExhausted { .. },
                ..
            })
        ));
        let replacement_listener = dispatcher.clone();
        let mut mismatched = response(
            dispatcher.node_cache.allocation_budget(),
            admitted.clone(),
            ControlOperationState::ProtocolSucceeded,
        );
        mismatched.point_id = 88;
        assert!(replacement_listener
            .on_write_point_response(Arc::new(NorthwardData::WritePointResponse(mismatched)))
            .is_err());
        assert_eq!(
            dispatcher
                .pending
                .lock()
                .map_err(owner_error)?
                .requests
                .len(),
            1
        );
        replacement_listener.on_write_point_response(Arc::new(
            NorthwardData::WritePointResponse(response(
                dispatcher.node_cache.allocation_budget(),
                admitted,
                ControlOperationState::ProtocolSucceeded,
            )),
        ))?;
        assert!(dispatcher
            .pending
            .lock()
            .map_err(owner_error)?
            .requests
            .is_empty());
        assert_eq!(
            dispatcher.pending.lock().map_err(owner_error)?.value_bytes,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn variable_payload_budget_is_shared_and_oversized_values_never_enter_the_queue(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (dispatcher, mut receiver, node, incarnation) =
            fixture(DataType::String, 3, 32, Transform::default())?;
        let cancel = CancellationToken::new();
        let value = Variant::String("x".repeat(32).into());
        let mut first = Box::pin(dispatcher.dispatch_write(
            incarnation,
            &node,
            &value,
            {
                let received_at = Instant::now();
                WriteTiming {
                    received_at,
                    deadline: received_at
                        .checked_add(Duration::from_secs(30))
                        .ok_or_else(|| NorthwardError::ConfigurationError {
                            message: "Test service deadline overflow".into(),
                        })?,
                }
            },
            &cancel,
        ));
        assert_waiting(first.as_mut()).await;
        assert!(matches!(
            dispatcher
                .dispatch_write(
                    incarnation,
                    &node,
                    &Variant::String("x".into()),
                    {
                        let received_at = Instant::now();
                        WriteTiming {
                            received_at,
                            deadline: received_at
                                .checked_add(Duration::from_secs(30))
                                .ok_or_else(|| NorthwardError::ConfigurationError {
                                    message: "Test service deadline overflow".into(),
                                })?,
                        }
                    },
                    &cancel
                )
                .await,
            Err(WriteDispatchFailure {
                cause: NorthwardError::ResourceExhausted { .. },
                ..
            })
        ));
        dispatcher.on_write_point_response(Arc::new(NorthwardData::WritePointResponse(
            response(
                dispatcher.node_cache.allocation_budget(),
                request(&mut receiver)?,
                ControlOperationState::ProtocolSucceeded,
            ),
        )))?;
        assert_eq!(first.await?, StatusCode::Good);
        assert!(matches!(
            dispatcher
                .dispatch_write(
                    incarnation,
                    &node,
                    &Variant::String("x".repeat(33).into()),
                    {
                        let received_at = Instant::now();
                        WriteTiming {
                            received_at,
                            deadline: received_at
                                .checked_add(Duration::from_secs(30))
                                .ok_or_else(|| NorthwardError::ConfigurationError {
                                    message: "Test service deadline overflow".into(),
                                })?,
                        }
                    },
                    &cancel
                )
                .await,
            Err(WriteDispatchFailure {
                cause: NorthwardError::ResourceExhausted { .. },
                ..
            })
        ));
        assert!(receiver.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn old_batch_deadline_and_cancelled_session_cannot_enqueue_a_later_node(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (dispatcher, mut receiver, node, incarnation) =
            fixture(DataType::Boolean, 1, 16, Transform::default())?;
        let cancel = CancellationToken::new();
        let value = Variant::Boolean(true);
        let entered = Instant::now() - Duration::from_secs(6);
        assert!(matches!(
            dispatcher
                .dispatch_write(
                    incarnation,
                    &node,
                    &value,
                    WriteTiming {
                        received_at: entered,
                        deadline: (entered).checked_add(Duration::from_secs(30)).ok_or_else(
                            || NorthwardError::ConfigurationError {
                                message: "Test service deadline overflow".into(),
                            }
                        )?
                    },
                    &cancel
                )
                .await,
            Err(WriteDispatchFailure {
                cause: NorthwardError::Timeout { .. },
                ..
            })
        ));
        cancel.cancel();
        assert!(matches!(
            dispatcher
                .dispatch_write(
                    incarnation,
                    &node,
                    &value,
                    {
                        let received_at = Instant::now();
                        WriteTiming {
                            received_at,
                            deadline: received_at
                                .checked_add(Duration::from_secs(30))
                                .ok_or_else(|| NorthwardError::ConfigurationError {
                                    message: "Test service deadline overflow".into(),
                                })?,
                        }
                    },
                    &cancel
                )
                .await,
            Err(WriteDispatchFailure {
                cause: NorthwardError::NotConnected,
                ..
            })
        ));
        assert!(receiver.try_recv().is_err());
        assert!(dispatcher
            .pending
            .lock()
            .map_err(owner_error)?
            .requests
            .is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn host_admission_rejection_without_device_metadata_releases_the_original_request(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (dispatcher, mut receiver, node, incarnation) =
            fixture(DataType::Boolean, 1, 16, Transform::default())?;
        let cancel = CancellationToken::new();
        let value = Variant::Boolean(true);
        let mut first = Box::pin(dispatcher.dispatch_write(
            incarnation,
            &node,
            &value,
            {
                let received_at = Instant::now();
                WriteTiming {
                    received_at,
                    deadline: received_at
                        .checked_add(Duration::from_secs(30))
                        .ok_or_else(|| NorthwardError::ConfigurationError {
                            message: "Test service deadline overflow".into(),
                        })?,
                }
            },
            &cancel,
        ));
        assert_waiting(first.as_mut()).await;
        let admitted = request(&mut receiver)?;
        let receiving = response_credit(
            dispatcher.node_cache.allocation_budget(),
            &admitted.request_id,
            ["", ""],
        );
        let message = receiving.format(format_args!("host admission is full"))?;
        dispatcher.on_write_point_response(Arc::new(NorthwardData::WritePointResponse(
            WritePointResponse::rejected(
                WritePointResponseTarget {
                    request_id: admitted.request_id,
                    point_id: admitted.point_id,
                    device_id: 0,
                    device_name: "".into(),
                    point_key: "".into(),
                },
                WritePointError::new(WritePointErrorKind::ResourceExhausted, message),
                Utc::now(),
                receiving,
            ),
        )))?;
        assert!(matches!(
            first.await,
            Err(WriteDispatchFailure {
                cause: NorthwardError::ResourceExhausted { .. },
                ..
            })
        ));
        assert!(dispatcher
            .pending
            .lock()
            .map_err(owner_error)?
            .requests
            .is_empty());
        Ok(())
    }
    /// A recent bridge entry cannot renew an already expired native service deadline.
    #[tokio::test]
    async fn original_service_deadline_refuses_recent_bridge_entry_before_host_admission(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (dispatcher, mut receiver, node, incarnation) =
            fixture(DataType::Boolean, 2, 32, Transform::default())?;
        let received_at = Instant::now();
        let timing = WriteTiming {
            received_at,
            deadline: received_at - Duration::from_nanos(1),
        };
        let result = dispatcher
            .dispatch_write(
                incarnation,
                &node,
                &Variant::Boolean(true),
                timing,
                &CancellationToken::new(),
            )
            .await;
        assert!(matches!(
            result,
            Err(WriteDispatchFailure {
                cause: NorthwardError::Timeout { .. },
                ..
            })
        ));
        assert!(receiver.try_recv().is_err());
        assert!(dispatcher
            .pending
            .lock()
            .map_err(owner_error)?
            .requests
            .is_empty());
        Ok(())
    }

    /// The original service budget bounds queue admission even when the host maximum is much longer.
    #[tokio::test]
    async fn original_service_deadline_bounds_full_host_queue_without_late_submission(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (dispatcher, mut receiver, node, incarnation) =
            fixture(DataType::Boolean, 2, 32, Transform::default())?;
        let cancel = CancellationToken::new();
        let value = Variant::Boolean(true);
        let entered = Instant::now();
        let mut first = Box::pin(dispatcher.dispatch_write(
            incarnation,
            &node,
            &value,
            WriteTiming {
                received_at: entered,
                deadline: entered + Duration::from_secs(2),
            },
            &cancel,
        ));
        assert_waiting(first.as_mut()).await;
        let received = Instant::now();
        let second = dispatcher.dispatch_write(
            incarnation,
            &node,
            &value,
            WriteTiming {
                received_at: received,
                deadline: received + Duration::from_millis(25),
            },
            &cancel,
        );
        let result = tokio::time::timeout(Duration::from_millis(250), second)
            .await
            .expect("original service deadline must bound host queue admission");
        assert!(matches!(
            result,
            Err(WriteDispatchFailure {
                cause: NorthwardError::Timeout { .. },
                ..
            })
        ));
        assert_eq!(
            dispatcher
                .pending
                .lock()
                .map_err(owner_error)?
                .requests
                .len(),
            1,
            "unsubmitted timed-out write retained admission ownership"
        );
        let intent = request(&mut receiver)?;
        assert!(
            receiver.try_recv().is_err(),
            "expired request was submitted to host queue"
        );
        dispatcher.on_write_point_response(Arc::new(NorthwardData::WritePointResponse(
            response(
                dispatcher.node_cache.allocation_budget(),
                intent,
                ControlOperationState::ProtocolSucceeded,
            ),
        )))?;
        assert_eq!(first.await?, StatusCode::Good);
        assert!(dispatcher
            .pending
            .lock()
            .map_err(owner_error)?
            .requests
            .is_empty());
        Ok(())
    }

    /// SDK intent authority reaches Core unchanged, including the original native receipt instant.
    #[tokio::test]
    async fn host_write_intent_retains_exact_original_receipt_and_effective_deadline(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for service_budget in [Duration::from_millis(100), Duration::from_secs(30)] {
            let (dispatcher, mut receiver, node, incarnation) =
                fixture(DataType::Boolean, 2, 32, Transform::default())?;
            let cancel = CancellationToken::new();
            let value = Variant::Boolean(true);
            let received_at = Instant::now() - Duration::from_millis(10);
            let original_deadline = received_at + service_budget;
            let host_max = Duration::from_millis(dispatcher.config.write_timeout_ms);
            let expected_deadline = received_at + service_budget.min(host_max);
            let mut write = Box::pin(dispatcher.dispatch_write(
                incarnation,
                &node,
                &value,
                WriteTiming {
                    received_at,
                    deadline: original_deadline,
                },
                &cancel,
            ));
            assert_waiting(write.as_mut()).await;
            let intent = request(&mut receiver)?;
            assert_eq!(
                intent.received_at, received_at,
                "bridge replaced the native receipt"
            );
            let timeout = intent
                .timeout_ms
                .ok_or_else(|| NorthwardError::ConfigurationError {
                    message: "Actual SDK write intent lost its deadline budget".into(),
                })?;
            assert_eq!(
                intent.received_at + Duration::from_millis(timeout),
                expected_deadline,
                "Core journal/driver authority differs from native/plugin-clamped deadline"
            );
            assert!(expected_deadline <= original_deadline);
            dispatcher.on_write_point_response(Arc::new(NorthwardData::WritePointResponse(
                response(
                    dispatcher.node_cache.allocation_budget(),
                    intent,
                    ControlOperationState::ProtocolSucceeded,
                ),
            )))?;
            assert_eq!(write.await?, StatusCode::Good);
        }
        Ok(())
    }
}
