//! S7 southward data-plane handle.
//!
//! This is the **only** hot-path object published by the SDK supervision loop.
//! It MUST be cheap to clone (`Arc`), safe to use concurrently, and avoid extra allocations.
//!
//! Design:
//! - The protocol session (`connection::Connection`) is attached/detached by `S7Session`.
//! - Data-plane methods fail fast with `ServiceUnavailable` when no active session exists.

use super::{
    connection::Connection,
    types::{S7Action, S7Channel, S7Device, S7Parameter, S7Point},
    value_codec::S7Codec,
};
use arc_swap::ArcSwapOption;
use chrono::Utc;
use ng_gateway_sdk::{
    collection::output::CollectionOutput,
    control::{ControlContext, ControlOutcome, ControlSendPhase},
    error::{DriverError, DriverResult},
    sample::PointSample,
    southward::{
        supervised::SouthwardHandle, types::AccessMode, validation::downcast_parameters,
        CollectItem, CollectionGroupKey, RuntimeAction, RuntimeDevice, RuntimeParameter,
        RuntimePoint,
    },
    value::{text::BoundedText, NGValue},
};
use ng_proto_s7::scalar::ScalarType;
use std::sync::Arc;
use tokio::time::timeout;
use tracing::instrument;

/// S7 data-plane handle published when the protocol session is Ready.
pub struct S7Handle {
    /// Typed runtime channel configuration.
    inner: Arc<S7Channel>,
    /// Current active protocol session (lock-free hot reads).
    session: ArcSwapOption<Connection>,
}

impl S7Handle {
    /// Collection group key namespace for grouping by channel.
    ///
    /// ASCII: "S7CH"
    const KIND_S7_CHANNEL: u32 = 0x5337_4348;

    /// Create a new handle for the given channel (no I/O).
    #[inline]
    pub fn new(inner: Arc<S7Channel>) -> Self {
        Self {
            inner,
            session: ArcSwapOption::from(None),
        }
    }

    /// Attach a protocol session for this attempt.
    ///
    /// This is called exactly once per attempt, after the session becomes Active.
    #[inline]
    pub(crate) fn attach_session(&self, session: Arc<Connection>) {
        self.session.store(Some(session));
    }

    /// Detach protocol session (best-effort).
    #[inline]
    pub(crate) fn detach_session(&self) {
        self.session.store(None);
    }

    #[inline]
    fn load_session(&self) -> DriverResult<Arc<Connection>> {
        self.session
            .load_full()
            .ok_or(DriverError::ServiceUnavailable)
    }
}

#[async_trait::async_trait]
impl SouthwardHandle for S7Handle {
    fn resolve_control_binding(
        &self,
        authority_id: ng_gateway_sdk::control_binding::PhysicalAuthorityId,
        request: ng_gateway_sdk::control::ControlBindingRequest<'_>,
    ) -> DriverResult<ng_gateway_sdk::control_binding::ControlBinding> {
        crate::control::resolve(authority_id, request)
    }

    fn collection_group_key(&self, device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        device
            .downcast_ref::<S7Device>()
            .map(|d| CollectionGroupKey::from_u64(Self::KIND_S7_CHANNEL, d.channel_id as u64))
    }

    #[inline]
    #[instrument(level = "debug", skip_all)]
    async fn collect_data(
        &self,
        items: &[CollectItem],
        context: ng_gateway_sdk::collection::CollectionContext,
    ) -> DriverResult<ng_gateway_sdk::collection::CollectionOutcome> {
        let mut output = CollectionOutput::new(
            &context,
            items
                .iter()
                .map(|(device, _)| (device.id(), device.device_name())),
            0,
        )?;
        let output = context
            .run(async {
                if items.is_empty() {
                    return Err(DriverError::ValidationError(
                        "collect_data called with empty items".to_string(),
                    ));
                }

                // Build one merged native point list; output storage is already admitted.
                let mut s7_points = Vec::new();

                for (dev_any, points_any) in items.iter() {
                    let dev = dev_any.downcast_ref::<S7Device>().ok_or(
                        DriverError::ConfigurationError(
                            "RuntimeDevice is not S7Device for S7Handle".into(),
                        ),
                    )?;
                    if dev.channel_id != self.inner.id {
                        return Err(DriverError::ConfigurationError(
                            "S7 collection device belongs to another channel".into(),
                        ));
                    }

                    for p_any in points_any.iter() {
                        let p = Arc::clone(p_any).downcast_arc::<S7Point>().map_err(|_| {
                            DriverError::ConfigurationError(
                                "S7 collection contains another point type".into(),
                            )
                        })?;
                        if p.device_id != dev.id {
                            return Err(DriverError::ConfigurationError(
                                "S7 collection point belongs to another device".into(),
                            ));
                        }
                        if !p.readable() {
                            continue;
                        }
                        s7_points.push(p);
                    }
                }

                if s7_points.is_empty() {
                    return Ok(output);
                }

                let session = self.load_session()?;

                // Batch read across all points with an outer deadline that caps total
                // collect_data duration. Without this, N batches each consuming nearly
                // `read_timeout` could exceed the collection interval by N×.
                // Outer deadline = 3× read_timeout (min 5 s) to cap the total duration when
                // AMQ-bounded waves cause `ceil(N / AMQ) × read_timeout` latency.
                let collect_timeout = tokio::time::Duration::from_millis(
                    self.inner
                        .connection_policy
                        .read_timeout_ms
                        .saturating_mul(3)
                        .max(5000),
                );
                let addresses = s7_points.iter().map(|p| &p.address).collect::<Vec<_>>();
                let results = match timeout(
                    collect_timeout,
                    session.read_addresses_typed(
                        &addresses,
                        context.deadline(),
                        context.cancellation().clone(),
                    ),
                )
                .await
                {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => return Err(DriverError::ExecutionError(e.to_string())),
                    Err(_) => return Err(DriverError::Timeout(collect_timeout)),
                };

                let mut text = BoundedText::default();
                for (p, it) in s7_points.iter().zip(results.iter()) {
                    let (Some(v), Some(received_at)) = (it.item.value.as_ref(), it.received_at)
                    else {
                        continue;
                    };
                    let Some(value) =
                        S7Codec::prepare(v, p.logical_data_type(), &p.transform, &mut text)
                    else {
                        continue;
                    };
                    let heap_bytes = value.heap_bytes()?;
                    output.project(p.id, heap_bytes, |expected| {
                        Ok(Some(PointSample::observed(
                            p.id,
                            Arc::clone(&expected.point_key),
                            NGValue::from(value),
                            received_at,
                        )))
                    })?;
                }
                Ok(output)
            })
            .await?;
        output.finish(Utc::now())
    }

    #[inline]
    #[instrument(level = "debug", skip_all)]
    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let authorization = context.target();
        if authorization.channel_id != self.inner.id
            || authorization.device_id != device.id()
            || device.channel_id() != self.inner.id
        {
            return Err(DriverError::InvalidStateError(
                "Control context does not own this driver/device route".into(),
            ));
        }
        let actual = self.resolve_control_binding(
            authorization.binding.authority_id,
            ng_gateway_sdk::control::ControlBindingRequest::Action {
                device: device.as_ref(),
                action: action.as_ref(),
                parameters: &parameters,
            },
        )?;
        if !authorization.binding.covers(&actual) {
            return Err(DriverError::InvalidStateError(
                "Control authorization does not cover the current physical write plan".into(),
            ));
        }

        action.downcast_ref::<S7Action>().ok_or_else(|| {
            DriverError::ConfigurationError("RuntimeAction is not S7Action".into())
        })?;
        device.downcast_ref::<S7Device>().ok_or_else(|| {
            DriverError::ConfigurationError("RuntimeDevice is not S7Device".into())
        })?;
        let resolved = downcast_parameters::<S7Parameter>(parameters)?;
        if resolved.is_empty() {
            return Err(DriverError::ValidationError(
                "S7 control has no parameters".into(),
            ));
        }
        let mut items = Vec::with_capacity(resolved.len());
        for (parameter, value) in &resolved {
            let size = ScalarType::try_from(parameter.address.transport_size)
                .map_err(|_| DriverError::ConfigurationError("invalid S7 transport size".into()))?;
            items.push((&parameter.address, S7Codec::from_value(value, size)?));
        }
        let session = self.load_session()?;
        let writes = session
            .prepare_write_addresses_typed(&items)
            .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        context.before_send(ControlSendPhase::Action).await?;
        crate::control::outcome(
            session
                .send_prepared_writes(writes, context.deadline(), context.cancellation().clone())
                .await,
        )
    }

    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let authorization = context.target();
        if authorization.channel_id != self.inner.id
            || authorization.device_id != device.id()
            || device.channel_id() != self.inner.id
        {
            return Err(DriverError::InvalidStateError(
                "Control context does not own this driver/device route".into(),
            ));
        }
        let actual = self.resolve_control_binding(
            authorization.binding.authority_id,
            ng_gateway_sdk::control::ControlBindingRequest::Point {
                device: device.as_ref(),
                point: point.as_ref(),
                value,
            },
        )?;
        if !authorization.binding.covers(&actual) {
            return Err(DriverError::InvalidStateError(
                "Control authorization does not cover the current physical write plan".into(),
            ));
        }

        let point = point
            .downcast_ref::<S7Point>()
            .ok_or_else(|| DriverError::ConfigurationError("RuntimePoint is not S7Point".into()))?;
        if !matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite) {
            return Err(DriverError::ValidationError(
                "point is not writeable".into(),
            ));
        }
        let size = ScalarType::try_from(point.address.transport_size)
            .map_err(|_| DriverError::ConfigurationError("invalid S7 transport size".into()))?;
        let value = S7Codec::from_value(value, size)?;
        let session = self.load_session()?;
        let writes = session
            .prepare_write_addresses_typed(&[(&point.address, value)])
            .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        context
            .before_send(ControlSendPhase::ParameterWrite)
            .await?;
        crate::control::outcome(
            session
                .send_prepared_writes(writes, context.deadline(), context.cancellation().clone())
                .await,
        )
    }
}
