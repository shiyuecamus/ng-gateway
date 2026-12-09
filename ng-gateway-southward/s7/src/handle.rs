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
use crate::control;
use arc_swap::ArcSwapOption;
use bytes::Bytes;
use chrono::Utc;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        phase::ControlSendPhase,
    },
    generation::CapabilityVersion,
    sample::PointSample,
    value::{text::BoundedText, NGValue},
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    collection::{
        compiled::CompiledProtocolPlan, output::CollectionOutput, plan::CollectionPlan,
        CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::{
        supervised::SouthwardHandle, types::AccessMode, validation::downcast_parameters,
        CollectItem, CollectionGroupKey, RuntimeAction, RuntimeDevice, RuntimeParameter,
        RuntimePoint,
    },
};
use ng_proto_s7::{planner::ReadPlan, scalar::ScalarType, variable::Variable};
use std::{mem, sync::Arc};
use tokio::time::{timeout, Duration};
use tracing::instrument;

/// Precompiled immutable S7 collection plan for one channel group and negotiated session.
#[derive(Debug)]
struct CompiledS7Plan {
    cache_key: CollectionPlanCacheKey,
    devices: Box<[(i32, Arc<str>)]>,
    points: Box<[Arc<S7Point>]>,
    read_plan: Option<ReadPlan>,
    frames: Box<[Bytes]>,
    lease: ByteLease,
}

impl CompiledProtocolPlan for CompiledS7Plan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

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
    pub fn new(inner: Arc<S7Channel>) -> Self {
        Self {
            inner,
            session: ArcSwapOption::from(None),
        }
    }

    /// Attach a protocol session for this attempt.
    ///
    /// This is called exactly once per attempt, after the session becomes Active.
    pub(crate) fn attach_session(&self, session: Arc<Connection>) {
        self.session.store(Some(session));
    }

    /// Detach protocol session (best-effort).
    pub(crate) fn detach_session(&self) {
        self.session.store(None);
    }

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
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        control::resolve(authority_id, request)
    }

    fn collection_group_key(&self, device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        device
            .downcast_ref::<S7Device>()
            .map(|d| CollectionGroupKey::from_u64(Self::KIND_S7_CHANNEL, d.channel_id as u64))
    }

    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        let session = self.session.load_full()?;
        let setup = session.negotiated_setup()?;
        Some(SessionCapabilities {
            version: CapabilityVersion::initial(),
            pdu_bytes: u32::from(setup.pdu_len),
            namespace_version: 0,
            max_items_per_request: session.max_items_per_request().min(u32::MAX as usize) as u32,
            max_in_flight_requests: setup.amq_caller,
        })
    }

    fn compile_collection_plan(
        &self,
        items: &[CollectItem],
        _expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        if items.is_empty() {
            return Err(DriverError::ValidationError(
                "compile_collection_plan called with empty items".to_string(),
            ));
        }

        let mut devices = Vec::with_capacity(items.len());
        let mut s7_points = Vec::new();
        let mut retained = mem::size_of::<CompiledS7Plan>();

        for (dev_any, points_any) in items {
            let dev = dev_any
                .downcast_ref::<S7Device>()
                .ok_or(DriverError::ConfigurationError(
                    "RuntimeDevice is not S7Device for S7Handle".into(),
                ))?;
            if dev.channel_id != self.inner.id {
                return Err(DriverError::ConfigurationError(
                    "S7 collection device belongs to another channel".into(),
                ));
            }
            let dev_name: Arc<str> = Arc::from(dev.device_name.as_str());
            retained = retained
                .saturating_add(mem::size_of::<(i32, Arc<str>)>())
                .saturating_add(dev_name.len());
            devices.push((dev.id, dev_name));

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
                retained = retained.saturating_add(mem::size_of::<Arc<S7Point>>());
                s7_points.push(p);
            }
        }

        let (read_plan, frames) = if s7_points.is_empty() {
            (None, Vec::new())
        } else {
            let session = self.load_session()?;
            let addresses = s7_points.iter().map(|p| &p.address).collect::<Vec<_>>();
            let (plan, frames) = session
                .compile_read_plan(&addresses)
                .map_err(|e| DriverError::ExecutionError(e.to_string()))?;
            for batch in &plan.batches {
                retained = retained
                    .saturating_add(mem::size_of::<Vec<Variable>>())
                    .saturating_add(batch.len().saturating_mul(mem::size_of::<Variable>()));
            }
            for frame in &frames {
                retained = retained
                    .saturating_add(mem::size_of::<Bytes>())
                    .saturating_add(frame.len());
            }
            (Some(plan), frames)
        };

        let lease = budget.reserve(retained).ok_or(DriverError::DataAdmission)?;
        Ok(Arc::new(CompiledS7Plan {
            cache_key: plan_key,
            devices: devices.into_boxed_slice(),
            points: s7_points.into_boxed_slice(),
            read_plan,
            frames: frames.into_boxed_slice(),
            lease,
        }))
    }

    #[instrument(level = "debug", skip_all)]
    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let compiled = plan.downcast_ref::<CompiledS7Plan>().ok_or_else(|| {
            DriverError::ConfigurationError("Unexpected compiled S7 collection plan".into())
        })?;
        let mut output = CollectionOutput::new(
            &context,
            compiled
                .devices
                .iter()
                .map(|(id, name)| (*id, name.as_ref())),
            0,
        )?;
        let output = context
            .run(async {
                let Some(read_plan) = compiled.read_plan.as_ref() else {
                    return Ok(output);
                };

                let session = self.load_session()?;

                // Outer deadline = 3x read_timeout (min 5 s) to cap the total duration when
                // AMQ-bounded waves cause `ceil(N / AMQ) x read_timeout` latency.
                let collect_timeout = Duration::from_millis(
                    self.inner
                        .connection_policy
                        .read_timeout_ms
                        .saturating_mul(3)
                        .max(5000),
                );
                let results = match timeout(
                    collect_timeout,
                    session.execute_compiled_reads(
                        read_plan,
                        &compiled.frames,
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
                for (p, it) in compiled.points.iter().zip(results.iter()) {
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
            ControlBindingRequest::Action {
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
        control::outcome(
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
            ControlBindingRequest::Point {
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
        control::outcome(
            session
                .send_prepared_writes(writes, context.deadline(), context.cancellation().clone())
                .await,
        )
    }
}
