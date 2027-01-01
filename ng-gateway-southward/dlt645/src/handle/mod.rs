//! DL/T 645 southward data-plane handle.
//!
//! This is the **only** hot-path object published by the SDK supervision loop.
//! It MUST be cheap to clone (`Arc`), safe to use concurrently, and avoid extra allocations.
//!
//! Design:
//! - The transport is established by `Dl645Connector`.
//! - A concrete protocol session (`dyn bus::Bus`) is attached/detached by
//!   `Dl645Session` (supervision layer).
//! - Data-plane methods fail fast with `ServiceUnavailable` when no active session exists.

use super::{
    bus::Bus,
    error::Error,
    types::{
        Dl645Action, Dl645Channel, Dl645Device, Dl645FunctionCode, Dl645Parameter, Dl645Point,
    },
    value_codec::Dl645ValueCodec,
};
use crate::control::{self, WriteProgress};
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use chrono::Utc;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        phase::ControlSendPhase,
    },
    sample::PointSample,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    allocation::Buffer,
    collection::{
        compiled::{CompiledProtocolPlan, PlanLayout},
        output::CollectionOutput,
        plan::CollectionPlan,
        CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::{
        supervised::SouthwardHandle, validation::downcast_parameters, CollectItem, RuntimeAction,
        RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::protocol::ReconnectHandle,
};
use ng_proto_dlt645::{
    address::Address,
    di::Di,
    error::Error as NativeError,
    request::{Request, Security},
};
use std::{
    ops::Range,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

#[cfg(test)]
#[path = "../../tests/unit/handle.rs"]
mod control_tests;

/// Concrete session wrapper needed for `ArcSwapOption` (trait objects are unsized).
pub struct SessionHandle(pub Arc<dyn Bus>);

/// DL/T 645 data-plane handle.
pub struct Dl645Handle {
    /// Runtime channel configuration.
    inner: Arc<Dl645Channel>,
    /// Current active protocol session (lock-free access).
    session: ArcSwapOption<SessionHandle>,
    /// Best-effort reconnect request handle (injected by `Dl645Session::init`).
    reconnect: OnceLock<ReconnectHandle>,
}

impl Dl645Handle {
    /// Create a new handle for the given channel (no I/O).
    pub fn new(inner: Arc<Dl645Channel>) -> Self {
        Self {
            inner,
            session: ArcSwapOption::from(None),
            reconnect: OnceLock::new(),
        }
    }

    /// Attach protocol session for this attempt.
    pub(crate) fn attach_session(&self, session: Arc<dyn Bus>) {
        self.session.store(Some(Arc::new(SessionHandle(session))));
    }

    /// Detach protocol session (best-effort).
    pub(crate) fn detach_session(&self) {
        self.session.store(None);
    }

    /// Inject reconnect handle (best-effort, idempotent).
    pub(crate) fn set_reconnect(&self, reconnect: ReconnectHandle) {
        let _ = self.reconnect.set(reconnect);
    }

    fn try_request_reconnect(&self, reason: &'static str) {
        if let Some(h) = self.reconnect.get() {
            let _ = h.try_request_reconnect(reason);
        }
    }

    fn load_session(&self) -> DriverResult<Arc<dyn Bus>> {
        self.session
            .load_full()
            .map(|h| Arc::clone(&h.0))
            .ok_or(DriverError::ServiceUnavailable)
    }

    /// Only a complete peer exception or queue admission failure preserves the current stream.
    fn on_bus_error(&self, error: &Error) {
        if !matches!(
            error,
            Error::Capacity | Error::Native(NativeError::Exception { .. })
        ) {
            self.try_request_reconnect("dlt645 original bus lease retired");
        }
    }

    pub(crate) fn prepare_control(
        &self,
        parameter: &Dl645Parameter,
        value: &NGValue,
        address: Address,
        security: Security,
    ) -> DriverResult<Request> {
        let version = self.inner.config.version.into();
        let native = |error: NativeError| DriverError::ValidationError(error.to_string());
        if matches!(
            parameter.function_code,
            Dl645FunctionCode::ClearMaxDemand | Dl645FunctionCode::ClearMeter
        ) && (parameter.wire_data_type() != DataType::Boolean
            || parameter.logical_data_type() != DataType::Boolean
            || !parameter.transform.is_identity_numeric()
            || !matches!(value, NGValue::Boolean(true)))
        {
            return Err(DriverError::ValidationError(
                "DL/T645 clear requires an explicit true Boolean execution value without transforms"
                    .into(),
            ));
        }
        let request = match parameter.function_code {
            Dl645FunctionCode::WriteData => {
                let di = parameter.di.ok_or_else(|| {
                    DriverError::ConfigurationError("DL/T645 WriteData requires DI".into())
                })?;
                Request::write(
                    version,
                    address,
                    Di(di),
                    &Dl645ValueCodec::encode_parameter_value(parameter, value)?,
                    security,
                )
            }
            Dl645FunctionCode::Freeze => {
                let NGValue::String(pattern) = value else {
                    return Err(DriverError::ValidationError(
                        "Freeze requires MMDDhhmm".into(),
                    ));
                };
                if pattern.len() != 8 || !pattern.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(DriverError::ValidationError(
                        "Freeze requires eight decimal digits, including explicit cyclic 99 fields"
                            .into(),
                    ));
                }
                let mut bytes = [0; 4];
                for (index, pair) in pattern.as_bytes().as_chunks::<2>().0.iter().enumerate() {
                    bytes[3 - index] = ((pair[0] - b'0') << 4) | (pair[1] - b'0');
                }
                Request::freeze(version, address, bytes)
            }
            Dl645FunctionCode::ClearMaxDemand => Request::clear_maximum(version, address, security),
            Dl645FunctionCode::ClearMeter => Request::clear_meter(version, address, security),
            Dl645FunctionCode::ClearEvents => {
                let NGValue::String(di) = value else {
                    return Err(DriverError::ValidationError(
                        "Event clear requires complete hexadecimal DI".into(),
                    ));
                };
                if di.len() != 8 || !di.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err(DriverError::ValidationError(
                        "DL/T645 event clear requires the complete eight-digit hexadecimal DI"
                            .into(),
                    ));
                }
                Request::clear_events(
                    version,
                    address,
                    di.parse::<Di>().map_err(native)?,
                    security,
                )
            }
            _ => {
                return Err(DriverError::ValidationError(
                    "DL/T645 function has no governed native execution path".into(),
                ))
            }
        };
        request.map_err(native)
    }

    async fn dispatch_controls(
        &self,
        requests: Vec<Request>,
        context: ControlContext,
        phase: ControlSendPhase,
    ) -> DriverResult<ControlOutcome> {
        let session = self.load_session()?;
        let mut progress = WriteProgress {
            total: requests.len(),
            ..Default::default()
        };
        context.preflight_batch(progress.completion_bound()).await?;
        context.before_send(phase).await?;
        for request in requests {
            if let Err(error) = context.remaining() {
                return progress.outcome(Some(error.to_string()));
            }
            progress.attempted += 1;
            match session
                .control(request, context.deadline(), context.cancellation().clone())
                .await
            {
                Ok(true) => progress.accepted += 1,
                Ok(false) => progress.unconfirmed += 1,
                Err(Error::Native(NativeError::Exception { raw })) => {
                    progress.rejection = Some(format!("0x{raw:02x}"));
                    return progress.outcome(None);
                }
                Err(Error::NotSent(reason)) => {
                    progress.attempted -= 1;
                    progress.not_sent += 1;
                    return progress.outcome(Some(reason));
                }
                Err(error) => {
                    self.try_request_reconnect("dlt645 control transport invalidated");
                    return progress.outcome(Some(error.to_string()));
                }
            }
        }
        progress.outcome(None)
    }
}

#[derive(Debug)]
struct CompiledDl645Group {
    di: u32,
    points: Range<usize>,
}

#[derive(Debug)]
struct CompiledDl645Point {
    point: Arc<Dl645Point>,
    ordinal: usize,
}

#[derive(Debug)]
struct CompiledDl645Plan {
    cache_key: CollectionPlanCacheKey,
    device_id: i32,
    device_name: Arc<str>,
    address: Address,
    groups: Box<[CompiledDl645Group]>,
    points: Box<[CompiledDl645Point]>,
    lease: ByteLease,
}

impl CompiledProtocolPlan for CompiledDl645Plan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

#[async_trait]
impl SouthwardHandle for Dl645Handle {
    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        control::resolve(self, self.inner.config.version, authority_id, request)
    }

    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        self.session.load().as_ref().map(|_| SessionCapabilities {
            pdu_bytes: 256,
            max_items_per_request: 1,
            ..SessionCapabilities::static_default()
        })
    }

    fn compile_collection_plan(
        &self,
        items: &[CollectItem],
        expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        let (device, data_points) = items.first().ok_or(DriverError::ValidationError(
            "collect_data called with empty items".to_string(),
        ))?;
        if items.len() != 1 {
            return Err(DriverError::ConfigurationError(
                "DL/T 645 driver does not support grouped collection".to_string(),
            ));
        }
        let d = device
            .downcast_ref::<Dl645Device>()
            .ok_or(DriverError::InvalidEntity(
                "Device is not a DL/T 645 device in this driver".to_string(),
            ))?;
        let count = data_points.len();
        if count != expected.points().len() {
            return Err(DriverError::ConfigurationError(
                "DL/T 645 point count differs from collection coverage".into(),
            ));
        }
        let fixed = PlanLayout::shared::<CompiledDl645Plan>()
            .shared_slice::<u8>(device.device_name().len())
            .array::<CompiledDl645Point>(count);
        let mut lease = fixed.reserve(budget)?;
        let mut ordered = Vec::new();
        ordered
            .try_reserve_exact(count)
            .map_err(|_| DriverError::DataAdmission)?;
        for (ordinal, runtime_point) in data_points.iter().enumerate() {
            let point = Arc::clone(runtime_point)
                .downcast_arc::<Dl645Point>()
                .map_err(|_| {
                    DriverError::InvalidEntity("Collection contains a non-DL/T645 point".into())
                })?;
            ordered.push(CompiledDl645Point { point, ordinal });
        }
        // Preserve sender order within a DI, then replace each temporary
        // input position with its canonical coverage ordinal exactly once.
        ordered.sort_unstable_by_key(|alias| (alias.point.di, alias.ordinal));
        let mut seen =
            Buffer::try_new(budget, count, |_| false).map_err(|_| DriverError::DataAdmission)?;
        for alias in &mut ordered {
            let point = &alias.point;
            let Some(index) = expected.point_index(point.id) else {
                return Err(DriverError::ConfigurationError(
                    "DL/T 645 point is absent from collection coverage".into(),
                ));
            };
            let entry = &expected.points()[index];
            if seen[index]
                || point.device_id != d.id
                || entry.device_id != d.id
                || entry.kind != point.r#type()
                || entry.scope != point.snapshot_scope()
                || entry.point_key.as_ref() != point.key()
            {
                return Err(DriverError::ConfigurationError(
                    "DL/T 645 alias differs from collection coverage".into(),
                ));
            }
            seen[index] = true;
            alias.ordinal = index;
        }
        drop(seen);
        let groups = ordered.chunk_by(|a, b| a.point.di == b.point.di).count();
        let retained = fixed.array::<CompiledDl645Group>(groups).bytes()?;
        if !lease.grow(retained - fixed.bytes()?) {
            return Err(DriverError::DataAdmission);
        }
        let mut ranges = Vec::new();
        ranges
            .try_reserve_exact(groups)
            .map_err(|_| DriverError::DataAdmission)?;
        let mut start = 0;
        for chunk in ordered.chunk_by(|a, b| a.point.di == b.point.di) {
            if chunk
                .iter()
                .any(|alias| alias.point.bcd != chunk[0].point.bcd)
            {
                return Err(DriverError::ConfigurationError(
                    "DL/T 645 aliases for one DI must agree on the physical BCD format".into(),
                ));
            }
            let end = start + chunk.len();
            ranges.push(CompiledDl645Group {
                di: chunk[0].point.di,
                points: start..end,
            });
            start = end;
        }
        let device_name = Arc::from(device.device_name());
        Ok(Arc::new(CompiledDl645Plan {
            cache_key: plan_key,
            device_id: d.id,
            device_name,
            address: d.address,
            groups: ranges.into_boxed_slice(),
            points: ordered.into_boxed_slice(),
            lease,
        }))
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let compiled = plan.downcast_ref::<CompiledDl645Plan>().ok_or_else(|| {
            DriverError::ConfigurationError("Unexpected compiled DL/T 645 plan".into())
        })?;
        let mut output = CollectionOutput::new(
            &context,
            [(compiled.device_id, compiled.device_name.as_ref())].into_iter(),
            0,
        )?;
        let output = context
            .run(async {
                if compiled.groups.is_empty() {
                    return Ok(output);
                }
                let session = self.load_session()?;
                let device_id = compiled.device_id;

                for group in compiled.groups.iter() {
                    let timeout_ms = self.inner.connection_policy.read_timeout_ms;
                    let timeout = context.timeout(Duration::from_millis(timeout_ms.max(1)))?;
                    let di = group.di;
                    let address = compiled.address;

                    let deadline = (Instant::now() + timeout).min(context.deadline());
                    let op_res = session
                        .read(address, Di(di), deadline, context.cancellation().clone())
                        .await;

                    match op_res {
                        Ok(resp) => {
                            for alias in &compiled.points[group.points.clone()] {
                                let point = &alias.point;
                                let heap_bytes =
                                    Dl645ValueCodec::projection_heap_bytes(point, resp.data.len())?;
                                output.project_at(
                                    alias.ordinal,
                                    point.id,
                                    heap_bytes,
                                    |expected| {
                                        let value = match Dl645ValueCodec::decode_point_value(
                                            point, &resp.data,
                                        ) {
                                            Ok(v) => v,
                                            Err(e) => {
                                                tracing::warn!(
                                                    device_id,
                                                    point = %point.key,
                                                    error = %e,
                                                    "DL/T 645 decode value error"
                                                );
                                                return Ok(None);
                                            }
                                        };

                                        Ok(Some(PointSample::observed(
                                            point.id,
                                            Arc::clone(&expected.point_key),
                                            value,
                                            resp.received_at,
                                        )))
                                    },
                                )?;
                            }
                        }
                        Err(e) => {
                            self.on_bus_error(&e);
                            tracing::warn!(
                                device_id,
                                di,
                                error = %e,
                                "DL/T 645 request error"
                            );
                        }
                    }
                }

                Ok(output)
            })
            .await?;
        output.finish(Utc::now())
    }

    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let authorization = context.target();
        if i32::from(authorization.channel_id) != self.inner.id
            || i32::from(authorization.device_id) != device.id()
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

        let device = device
            .downcast_ref::<Dl645Device>()
            .ok_or_else(|| DriverError::InvalidEntity("Device is not DL/T645".into()))?;
        action
            .downcast_ref::<Dl645Action>()
            .ok_or_else(|| DriverError::InvalidEntity("Action is not DL/T645".into()))?;
        let parameters = downcast_parameters::<Dl645Parameter>(parameters)?;
        if parameters.is_empty() {
            return Err(DriverError::ValidationError(
                "DL/T645 action has no parameters".into(),
            ));
        }
        let security = device.security;
        let mut requests = Vec::with_capacity(parameters.len());
        for (parameter, value) in &parameters {
            requests.push(self.prepare_control(parameter, value, device.address, security)?);
        }
        self.dispatch_controls(requests, context, ControlSendPhase::Action)
            .await
    }

    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let authorization = context.target();
        if i32::from(authorization.channel_id) != self.inner.id
            || i32::from(authorization.device_id) != device.id()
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

        let d = device
            .downcast_ref::<Dl645Device>()
            .ok_or_else(|| DriverError::InvalidEntity("Device is not DL/T645".into()))?;
        let point = point
            .downcast_ref::<Dl645Point>()
            .ok_or_else(|| DriverError::InvalidEntity("Point is not DL/T645".into()))?;
        let param = control::point_parameter(point)?;
        let request = self.prepare_control(&param, value, d.address, d.security)?;
        self.dispatch_controls(vec![request], context, ControlSendPhase::ParameterWrite)
            .await
    }
}
