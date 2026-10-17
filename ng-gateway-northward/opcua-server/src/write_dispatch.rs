use crate::{config::OpcuaServerPluginConfig, node_cache::NodeCache};
use chrono::{DateTime as ChronoDateTime, Utc};
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    northward::{
        model::{PointMeta, WritePoint, WritePointErrorKind, WritePointResponse, WritePointResult},
        runtime_api::NorthwardRuntimeApi,
        NorthwardEvent,
    },
    southward::types::DataType,
    value::NGValue,
};
use opcua::types::{NodeId, StatusCode, Variant};
use std::{
    collections::HashMap,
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

/// A retained host request owns both its reply and its value-byte reservation.
struct PendingWrite {
    point_id: i32,
    device_id: i32,
    value_bytes: usize,
    reply: oneshot::Sender<WritePointResponse>,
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
    events_tx: mpsc::Sender<NorthwardEvent>,
    pending: Arc<Mutex<PendingWrites>>,
}

impl WriteDispatcher {
    pub fn new(
        config: Arc<OpcuaServerPluginConfig>,
        runtime: Arc<dyn NorthwardRuntimeApi>,
        node_cache: Arc<NodeCache>,
        events_tx: mpsc::Sender<NorthwardEvent>,
    ) -> NorthwardResult<Self> {
        config.validate_write_limits()?;
        Ok(Self {
            config,
            runtime,
            node_cache,
            events_tx,
            pending: Arc::new(Mutex::new(PendingWrites::default())),
        })
    }

    /// A batch supplies one original entry time; neither queueing nor later nodes renew it.
    pub async fn dispatch_write(
        &self,
        node_id: &NodeId,
        value: &Variant,
        received_at: Instant,
        cancel: &CancellationToken,
    ) -> NorthwardResult<StatusCode> {
        let deadline = received_at
            .checked_add(Duration::from_millis(self.config.write_timeout_ms))
            .ok_or_else(|| NorthwardError::ConfigurationError {
                message: "Write deadline overflow".into(),
            })?;
        self.check_admission_time(deadline, cancel)?;
        let point_id =
            self.node_cache
                .get_point_id(node_id)
                .ok_or_else(|| NorthwardError::NotFound {
                    entity: format!("node_id:{node_id}"),
                })?;
        let meta =
            self.runtime
                .get_point_meta(point_id)
                .ok_or_else(|| NorthwardError::NotFound {
                    entity: format!("point:{point_id}"),
                })?;
        ensure_writeable(meta.as_ref())?;
        let value_bytes = match value {
            Variant::String(value) => value.as_ref().len(),
            Variant::ByteString(value) => value.as_ref().len(),
            _ => 16,
        };
        if value_bytes > self.config.write_max_value_bytes {
            return Err(NorthwardError::ResourceExhausted {
                resource: "OPC UA write value bytes".into(),
            });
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
                });
            }
            if pending.requests.contains_key(&request_id) {
                return Err(NorthwardError::GatewayError {
                    reason: "Duplicate generated write identity".into(),
                });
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
            timeout_ms: Some(self.config.write_timeout_ms),
        };
        let deadline = TokioInstant::from_std(deadline);
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(NorthwardError::NotConnected),
            _ = sleep_until(deadline) => return Err(self.timeout_error()),
            result = self.events_tx.reserve() => result.map_err(|_| NorthwardError::NotConnected)?,
        };
        self.check_admission_time(deadline.into_std(), cancel)?;
        // There is no suspension point between transferring the request and its reservation.
        registration.submitted = true;
        permit.send(NorthwardEvent::WritePoint(request));
        let response = tokio::select! {
            biased;
            response = wait => response.map_err(|_| NorthwardError::GatewayError { reason: "Host write response owner closed".into() })?,
            _ = cancel.cancelled() => return Err(NorthwardError::NotConnected),
            _ = sleep_until(deadline) => return Err(self.timeout_error()),
        };
        match response.result {
            WritePointResult::Operation { receipt } => match receipt.state {
                ng_gateway_sdk::control_operation::ControlOperationState::ServiceAccepted => {
                    Ok(StatusCode::GoodCompletesAsynchronously)
                }
                ng_gateway_sdk::control_operation::ControlOperationState::ProtocolSucceeded => {
                    Ok(StatusCode::Good)
                }
                _ => Err(NorthwardError::GatewayError {
                    reason: format!(
                        "Control operation {} is {:?}: {}",
                        receipt.operation_id, receipt.state, receipt.reason
                    ),
                }),
            },
            WritePointResult::Rejected { error } => Err(map_write_point_error(
                &error.kind,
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
    pub fn on_write_point_response(&self, response: WritePointResponse) -> NorthwardResult<()> {
        let pending = {
            let mut pending = self.pending.lock().map_err(owner_error)?;
            if let Some(request) = pending.requests.get(&response.request_id) {
                let unresolved_rejection = response.device_id == 0
                    && matches!(response.result, WritePointResult::Rejected { .. });
                if request.point_id != response.point_id
                    || (request.device_id != response.device_id && !unresolved_rejection)
                {
                    return Err(NorthwardError::GatewayError {
                        reason: "Write response target differs from the admitted request".into(),
                    });
                }
            }
            pending.remove(&response.request_id)
        };
        if let Some(pending) = pending {
            if pending.reply.send(response).is_err() {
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

fn ensure_writeable(meta: &PointMeta) -> Result<(), NorthwardError> {
    if meta.writable() {
        Ok(())
    } else {
        Err(NorthwardError::ValidationFailed {
            reason: "point is not writable".to_string(),
        })
    }
}

fn variant_to_value(meta: &PointMeta, v: &Variant) -> Result<NGValue, NorthwardError> {
    let type_mismatch = || NorthwardError::ValidationFailed {
        reason: format!("type mismatch: expected {:?}", meta.data_type),
    };

    Ok(match meta.data_type {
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
            _ => return Err(type_mismatch()),
        },
        DataType::Float64 => match v {
            Variant::Double(x) if x.is_finite() => NGValue::Float64(*x),
            _ => return Err(type_mismatch()),
        },
        DataType::String => match v {
            Variant::String(s) => NGValue::String(Arc::<str>::from(s.to_string())),
            _ => return Err(type_mismatch()),
        },
        DataType::Binary => match v {
            Variant::ByteString(bs) => NGValue::Binary(bytes::Bytes::copy_from_slice(bs.as_ref())),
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

fn map_write_point_error(
    kind: &WritePointErrorKind,
    message: &str,
    point_id: i32,
    device_id: i32,
) -> NorthwardError {
    match kind {
        WritePointErrorKind::NotFound => NorthwardError::NotFound {
            entity: format!("point:{point_id}"),
        },
        WritePointErrorKind::NotWriteable => NorthwardError::ValidationFailed {
            reason: "point is not writeable".to_string(),
        },
        WritePointErrorKind::TypeMismatch => NorthwardError::ValidationFailed {
            reason: format!("type mismatch: {message}"),
        },
        WritePointErrorKind::OutOfRange => NorthwardError::ValidationFailed {
            reason: format!("out of range: {message}"),
        },
        WritePointErrorKind::NotConnected => NorthwardError::NotConnected,
        WritePointErrorKind::ResourceExhausted => NorthwardError::ResourceExhausted {
            resource: message.to_string(),
        },
        WritePointErrorKind::InvalidRequest => NorthwardError::ValidationFailed {
            reason: message.to_string(),
        },
        WritePointErrorKind::QueueTimeout => NorthwardError::Timeout {
            timeout_ms: 0,
            operation: "write queue timeout".to_string(),
        },
        WritePointErrorKind::DriverError => NorthwardError::GatewayError {
            reason: format!("driver error (device {device_id}): {message}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_sdk::{
        control_operation::{ControlOperationState, ControlReceipt},
        northward::{model::WritePointError, runtime_api::ScopeChange},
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
    ) -> NorthwardResult<(WriteDispatcher, mpsc::Receiver<NorthwardEvent>, NodeId)> {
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
            transform: Transform::default(),
            description: None,
        });
        let cache = Arc::new(NodeCache::new());
        let node = NodeId::new(2, "value");
        cache.upsert(7, node.clone());
        let (sender, receiver) = mpsc::channel(1);
        let dispatcher = WriteDispatcher::new(config, Arc::new(Runtime(meta)), cache, sender)?;
        Ok((dispatcher, receiver, node))
    }

    async fn assert_waiting<F: Future>(mut future: Pin<&mut F>) {
        poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    fn response(request: WritePoint, state: ControlOperationState) -> WritePointResponse {
        WritePointResponse {
            request_id: request.request_id,
            point_id: request.point_id,
            device_id: 3,
            device_name: "device".into(),
            point_key: "value".into(),
            completed_at: Utc::now(),
            result: WritePointResult::Operation {
                receipt: ControlReceipt {
                    operation_id: Uuid::new_v4(),
                    state,
                    phase: None,
                    reason: "test host evidence".into(),
                    evidence: None,
                },
            },
        }
    }

    fn request(receiver: &mut mpsc::Receiver<NorthwardEvent>) -> NorthwardResult<WritePoint> {
        match receiver.try_recv() {
            Ok(NorthwardEvent::WritePoint(request)) => Ok(request),
            other => Err(NorthwardError::GatewayError {
                reason: format!("expected admitted write, got {other:?}"),
            }),
        }
    }

    #[tokio::test]
    async fn cancelling_before_queue_admission_releases_count_and_bytes() -> NorthwardResult<()> {
        let (dispatcher, mut receiver, node) = fixture(DataType::Boolean, 2, 32)?;
        let cancel = CancellationToken::new();
        let value = Variant::Boolean(true);
        let mut first = Box::pin(dispatcher.dispatch_write(&node, &value, Instant::now(), &cancel));
        assert_waiting(first.as_mut()).await;
        let mut blocked =
            Box::pin(dispatcher.dispatch_write(&node, &value, Instant::now(), &cancel));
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
        dispatcher.on_write_point_response(response(
            request(&mut receiver)?,
            ControlOperationState::ServiceAccepted,
        ))?;
        assert_eq!(first.await?, StatusCode::GoodCompletesAsynchronously);
        assert!(receiver.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn admitted_caller_cancellation_retains_bounded_host_ownership_until_late_response(
    ) -> NorthwardResult<()> {
        let (dispatcher, mut receiver, node) = fixture(DataType::Boolean, 1, 16)?;
        let cancel = CancellationToken::new();
        let value = Variant::Boolean(true);
        let received = Instant::now();
        let mut first = Box::pin(dispatcher.dispatch_write(&node, &value, received, &cancel));
        assert_waiting(first.as_mut()).await;
        let admitted = request(&mut receiver)?;
        assert_eq!(admitted.received_at, received);
        assert_ne!(admitted.request_id, admitted.idempotency_key);
        drop(first);
        assert!(matches!(
            dispatcher
                .dispatch_write(&node, &value, Instant::now(), &cancel)
                .await,
            Err(NorthwardError::ResourceExhausted { .. })
        ));
        let replacement_listener = dispatcher.clone();
        let mut mismatched = response(admitted.clone(), ControlOperationState::ProtocolSucceeded);
        mismatched.point_id = 88;
        assert!(replacement_listener
            .on_write_point_response(mismatched)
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
        replacement_listener.on_write_point_response(response(
            admitted,
            ControlOperationState::ProtocolSucceeded,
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
    ) -> NorthwardResult<()> {
        let (dispatcher, mut receiver, node) = fixture(DataType::String, 3, 32)?;
        let cancel = CancellationToken::new();
        let value = Variant::String("x".repeat(32).into());
        let mut first = Box::pin(dispatcher.dispatch_write(&node, &value, Instant::now(), &cancel));
        assert_waiting(first.as_mut()).await;
        assert!(matches!(
            dispatcher
                .dispatch_write(&node, &Variant::String("x".into()), Instant::now(), &cancel)
                .await,
            Err(NorthwardError::ResourceExhausted { .. })
        ));
        dispatcher.on_write_point_response(response(
            request(&mut receiver)?,
            ControlOperationState::ProtocolSucceeded,
        ))?;
        assert_eq!(first.await?, StatusCode::Good);
        assert!(matches!(
            dispatcher
                .dispatch_write(
                    &node,
                    &Variant::String("x".repeat(33).into()),
                    Instant::now(),
                    &cancel
                )
                .await,
            Err(NorthwardError::ResourceExhausted { .. })
        ));
        assert!(receiver.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn old_batch_deadline_and_cancelled_session_cannot_enqueue_a_later_node(
    ) -> NorthwardResult<()> {
        let (dispatcher, mut receiver, node) = fixture(DataType::Boolean, 1, 16)?;
        let cancel = CancellationToken::new();
        let value = Variant::Boolean(true);
        let entered = Instant::now() - Duration::from_secs(6);
        assert!(matches!(
            dispatcher
                .dispatch_write(&node, &value, entered, &cancel)
                .await,
            Err(NorthwardError::Timeout { .. })
        ));
        cancel.cancel();
        assert!(matches!(
            dispatcher
                .dispatch_write(&node, &value, Instant::now(), &cancel)
                .await,
            Err(NorthwardError::NotConnected)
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
    ) -> NorthwardResult<()> {
        let (dispatcher, mut receiver, node) = fixture(DataType::Boolean, 1, 16)?;
        let cancel = CancellationToken::new();
        let value = Variant::Boolean(true);
        let mut first = Box::pin(dispatcher.dispatch_write(&node, &value, Instant::now(), &cancel));
        assert_waiting(first.as_mut()).await;
        let admitted = request(&mut receiver)?;
        dispatcher.on_write_point_response(WritePointResponse::rejected(
            admitted.request_id,
            admitted.point_id,
            0,
            "".into(),
            "".into(),
            WritePointError::new(
                WritePointErrorKind::ResourceExhausted,
                "host admission is full",
            ),
            Utc::now(),
        ))?;
        assert!(matches!(
            first.await,
            Err(NorthwardError::ResourceExhausted { .. })
        ));
        assert!(dispatcher
            .pending
            .lock()
            .map_err(owner_error)?
            .requests
            .is_empty());
        Ok(())
    }
}
