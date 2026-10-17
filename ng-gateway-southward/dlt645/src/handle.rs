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
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use ng_gateway_sdk::{
    control::{ControlContext, ControlOutcome, ControlSendPhase},
    error::{DriverError, DriverResult},
    northward::{
        model::{AttributeData, TelemetryData},
        NorthwardData,
    },
    sample::PointSample,
    southward::{
        supervised::SouthwardHandle,
        types::{AccessMode, DataPointType, DataType},
        validation::downcast_parameters,
        CollectItem, RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::protocol::ReconnectHandle,
    value::NGValue,
};
use ng_proto_dlt645::{
    address::Address,
    di::Di,
    error::Error as NativeError,
    request::{Request, Security},
};
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

#[cfg(test)]
#[path = "../tests/unit/handle.rs"]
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
    #[inline]
    pub fn new(inner: Arc<Dl645Channel>) -> Self {
        Self {
            inner,
            session: ArcSwapOption::from(None),
            reconnect: OnceLock::new(),
        }
    }

    /// Attach protocol session for this attempt.
    #[inline]
    pub(crate) fn attach_session(&self, session: Arc<dyn Bus>) {
        self.session.store(Some(Arc::new(SessionHandle(session))));
    }

    /// Detach protocol session (best-effort).
    #[inline]
    pub(crate) fn detach_session(&self) {
        self.session.store(None);
    }

    /// Inject reconnect handle (best-effort, idempotent).
    #[inline]
    pub(crate) fn set_reconnect(
        &self,
        reconnect: ng_gateway_sdk::supervision::protocol::ReconnectHandle,
    ) {
        let _ = self.reconnect.set(reconnect);
    }

    #[inline]
    fn try_request_reconnect(&self, reason: &'static str) {
        if let Some(h) = self.reconnect.get() {
            let _ = h.try_request_reconnect(reason);
        }
    }

    #[inline]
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
                for (index, pair) in pattern.as_bytes().chunks_exact(2).enumerate() {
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
        context.before_send(phase).await?;
        let total = requests.len();
        let mut progress = crate::control::WriteProgress {
            total,
            ..Default::default()
        };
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

#[async_trait]
impl SouthwardHandle for Dl645Handle {
    fn resolve_control_binding(
        &self,
        authority_id: ng_gateway_sdk::control_binding::PhysicalAuthorityId,
        request: ng_gateway_sdk::control::ControlBindingRequest<'_>,
    ) -> DriverResult<ng_gateway_sdk::control_binding::ControlBinding> {
        crate::control::resolve(self, self.inner.config.version, authority_id, request)
    }

    async fn collect_data(
        &self,
        items: &[CollectItem],
        context: ng_gateway_sdk::collection::CollectionContext,
    ) -> DriverResult<ng_gateway_sdk::collection::CollectionOutcome> {
        let data = context
            .run(async {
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

                let session = self.load_session()?;
                let device_id = d.id;
                let device_name = d.device_name.clone();

                let mut concrete_points = data_points
                    .iter()
                    .map(|point| {
                        Arc::clone(point).downcast_arc::<Dl645Point>().map_err(|_| {
                            DriverError::InvalidEntity(
                                "Collection contains a non-DL/T645 point".into(),
                            )
                        })
                    })
                    .collect::<DriverResult<Vec<_>>>()?;
                if concrete_points.is_empty() {
                    return Ok(Vec::new());
                }

                concrete_points.sort_by_key(|point| point.di);
                let mut result = Vec::with_capacity(concrete_points.len());

                for points in concrete_points.chunk_by(|left, right| left.di == right.di) {
                    let timeout_ms = self.inner.connection_policy.read_timeout_ms;
                    let timeout = context.timeout(Duration::from_millis(timeout_ms.max(1)))?;
                    let di = points[0].di;
                    let address = d.address;

                    let deadline = (Instant::now() + timeout).min(context.deadline());
                    let op_res = session
                        .read(address, Di(di), deadline, context.cancellation().clone())
                        .await;

                    match op_res {
                        Ok(resp) => {
                            for point in points {
                                let value =
                                    match Dl645ValueCodec::decode_point_value(point, &resp.data) {
                                        Ok(v) => v,
                                        Err(e) => {
                                            tracing::warn!(
                                                device_id,
                                                point = %point.key,
                                                error = %e,
                                                "DL/T 645 decode value error"
                                            );
                                            continue;
                                        }
                                    };

                                match point.r#type {
                                    DataPointType::Telemetry => {
                                        let data = TelemetryData::new(
                                            device_id,
                                            device_name.clone(),
                                            vec![PointSample::observed(
                                                point.id,
                                                Arc::<str>::from(point.key.as_str()),
                                                value,
                                                resp.received_at,
                                            )],
                                        );
                                        result.push(NorthwardData::Telemetry(data));
                                    }
                                    DataPointType::Attribute => {
                                        let data = AttributeData::new_client_attributes(
                                            device_id,
                                            device_name.clone(),
                                            vec![PointSample::observed(
                                                point.id,
                                                Arc::<str>::from(point.key.as_str()),
                                                value,
                                                resp.received_at,
                                            )],
                                        );
                                        result.push(NorthwardData::Attributes(data));
                                    }
                                }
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

                Ok(result)
            })
            .await?;
        ng_gateway_sdk::collection::CollectionOutcome::from_data(&context, data)
    }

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
        let security = device.security_params()?;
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

        let d = device
            .downcast_ref::<Dl645Device>()
            .ok_or_else(|| DriverError::InvalidEntity("Device is not DL/T645".into()))?;
        let point = point
            .downcast_ref::<Dl645Point>()
            .ok_or_else(|| DriverError::InvalidEntity("Point is not DL/T645".into()))?;
        if !matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite) {
            return Err(DriverError::ValidationError(
                "point is not writeable".into(),
            ));
        }
        let param = Dl645Parameter {
            name: point.name.clone(),
            key: point.key.clone(),
            data_type: point.wire_data_type(),
            required: true,
            default_value: None,
            max_value: point.max_value,
            min_value: point.min_value,
            decimals: point.decimals,
            bcd_bytes: point.bcd_bytes,
            bcd_signed: point.bcd_signed,
            function_code: Dl645FunctionCode::WriteData,
            di: Some(point.di),
            transform: point.transform,
        };
        let request = self.prepare_control(&param, value, d.address, d.security_params()?)?;
        self.dispatch_controls(vec![request], context, ControlSendPhase::ParameterWrite)
            .await
    }
}
