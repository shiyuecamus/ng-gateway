//! Resolve authenticated intent against one runtime generation before durable dispatch.

use crate::{
    configuration::ChannelOperationGates,
    control::{ControlAdmission, ControlCoordinator, ControlLaunch, ControlUserAuthorization},
    northward::{AppActor, NGNorthwardManager},
    southward::NGSouthwardManager,
};
use chrono::Utc;
use ng_gateway_common::metrics::control::ControlResult;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{
    authentication::{AuthenticationAuthority, Permission},
    domain::{
        control::{ControlOperation, ControlRegistration},
        control_request::{
            CancelControlRequest, ControlCaller, ControlOperationDetails, ControlRequest,
            ControlValue,
        },
    },
    enums::common::{EntityType, Operation},
};
use ng_gateway_repository::{control_authority::ControlAuthorityRepository, ActionRepository};
use ng_gateway_sdk::{
    control::{ControlBindingRequest, ControlContext, ControlOutcome, ControlTarget},
    error::{DriverError, DriverResult},
    ingress::SampleIngress,
    southward::{
        codec::ValueCodec,
        types::AccessMode,
        validation::{ActionInputLimits, ActionInputs},
        Driver, RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    value::NGValue,
};
use sea_orm::DatabaseConnection;
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    io::{self, Write},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::{timeout_at, Instant as TokioInstant};
use uuid::Uuid;

/// Control resolution and runtime fencing, shared by HTTP and authenticated northward ingress.
pub(crate) struct ControlRuntime {
    authentication: Arc<dyn AuthenticationAuthority>,
    pub(crate) coordinator: Arc<ControlCoordinator>,
    db: DatabaseConnection,
    southward: Arc<NGSouthwardManager>,
    northward: Arc<NGNorthwardManager>,
    gates: Arc<ChannelOperationGates>,
}

/// Immutable resolved inputs. No driver may resolve a different configured target later.
enum Invocation {
    Point {
        point: Arc<dyn RuntimePoint>,
        value: NGValue,
    },
    Action {
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
    },
}

impl Invocation {
    fn binding_request<'a>(&'a self, device: &'a dyn RuntimeDevice) -> ControlBindingRequest<'a> {
        match self {
            Self::Point { point, value } => ControlBindingRequest::Point {
                device,
                point: point.as_ref(),
                value,
            },
            Self::Action { action, parameters } => ControlBindingRequest::Action {
                device,
                action: action.as_ref(),
                parameters,
            },
        }
    }

    async fn execute(
        self,
        driver: Arc<dyn Driver>,
        device: Arc<dyn RuntimeDevice>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        match self {
            Self::Point { point, value } => {
                driver.write_point(device, point, &value, context).await
            }
            Self::Action { action, parameters } => {
                driver
                    .execute_action(device, action, parameters, context)
                    .await
            }
        }
    }
}

impl ControlRuntime {
    /// Only the original human operator can request cancellation on its retained owner.
    pub(crate) async fn cancel_operation(
        &self,
        id: Uuid,
        request: CancelControlRequest,
        principal: ng_gateway_models::authentication::AuthenticatedPrincipal,
    ) -> NGResult<ControlOperation> {
        request.validate()?;
        let admission = self.coordinator.admit_preflight()?;
        let operation = self.coordinator.get(id).await?.ok_or_else(|| {
            NGError::ConfigurationError("Original control operation is absent".into())
        })?;
        if operation.principal != format!("user:{}", principal.user_id) {
            return Err(ng_gateway_error::auth::AuthError::Forbidden.into());
        }
        let lease = self
            .authentication
            .control_lease(
                &principal,
                Permission::operation(EntityType::Point, Operation::Write, "point:write"),
            )
            .await?;
        let decision = self.authentication.dispatch_authorization(&lease).await?;
        admission.release();
        self.coordinator
            .request_cancellation(id, request, principal, decision.policy_revision)
            .await
    }
    pub(crate) fn new(
        authentication: Arc<dyn AuthenticationAuthority>,
        coordinator: Arc<ControlCoordinator>,
        db: DatabaseConnection,
        southward: Arc<NGSouthwardManager>,
        northward: Arc<NGNorthwardManager>,
        gates: Arc<ChannelOperationGates>,
    ) -> Arc<Self> {
        Arc::new(Self {
            authentication,
            coordinator,
            db,
            southward,
            northward,
            gates,
        })
    }

    /// Resolve only after checking the original idempotency intent, including while offline.
    pub(crate) async fn submit(
        &self,
        request: ControlRequest,
        caller: ControlCaller,
        source: Option<Arc<AppActor>>,
    ) -> NGResult<ControlOperation> {
        let preflight = self.coordinator.admit_preflight()?;
        let client_request = bounded_json(
            &ClientIntent {
                request: &request,
                timeout_ms: caller.timeout_ms,
                expected_target: &caller.expected_target,
                expected_configuration_revision: caller
                    .expected_configuration_revision
                    .map(|revision| revision.to_string()),
            },
            self.coordinator.capacity().max_request_bytes,
        )?;
        if let Some(existing) = self
            .coordinator
            .existing(
                &caller.principal,
                &caller.scope,
                &caller.idempotency_key,
                &client_request,
            )
            .await?
        {
            return Ok(existing);
        }
        self.authentication.refresh().await?;
        if !self.authentication.control_ready() {
            return Err(NGError::ServiceUnavailable);
        }
        match (&caller.user, &source) {
            (Some(user), None) if caller.principal == format!("user:{}", user.user_id) => {}
            (None, Some(app)) if caller.principal == format!("app:{}", app.app_id()) => {}
            _ => {
                return Err(NGError::Authentication(
                    ng_gateway_error::auth::AuthError::Forbidden,
                ))
            }
        }
        let admission = self.coordinator.admit()?;
        preflight.release();
        let timeout = self.coordinator.timeout(caller.timeout_ms)?;
        let deadline = caller
            .received_at
            .checked_add(timeout)
            .ok_or_else(|| NGError::ConfigurationError("Control deadline overflow".into()))?;
        timeout_at(
            TokioInstant::from_std(deadline),
            self.resolve_and_launch(request, caller, source, client_request, deadline, admission),
        )
        .await
        .map_err(|_| NGError::Timeout(Duration::ZERO))?
    }

    async fn resolve_and_launch(
        &self,
        request: ControlRequest,
        caller: ControlCaller,
        source: Option<Arc<AppActor>>,
        client_request: Value,
        deadline: Instant,
        admission: ControlAdmission,
    ) -> NGResult<ControlOperation> {
        let user_authority = if let Some(user) = &caller.user {
            let permission = match &request {
                ControlRequest::PointWrite { .. } | ControlRequest::DevicePointWrite { .. } => {
                    Permission::operation(EntityType::Point, Operation::Write, "point:write")
                }
                _ => Permission::Any(vec![
                    Permission::AnyRole(vec![
                        ng_gateway_models::constants::SYSTEM_ADMIN_ROLE_CODE.into()
                    ]),
                    Permission::Resource {
                        resource: EntityType::Action.to_string(),
                        operation: Operation::DoAction.to_string(),
                    },
                ]),
            };
            Some(ControlUserAuthorization {
                authority: Arc::clone(&self.authentication),
                lease: self.authentication.control_lease(user, permission).await?,
            })
        } else {
            None
        };
        let device_id = self.resolve_device(&request).await?;
        let device = self
            .southward
            .get_device(device_id)
            .ok_or_else(|| NGError::ConfigurationError("Control device is unavailable".into()))?;
        let channel_id = device.config.channel_id();
        if caller
            .expected_target
            .channel_id
            .is_some_and(|expected| expected != channel_id)
            || caller
                .expected_target
                .device_id
                .is_some_and(|expected| expected != device_id)
        {
            return Err(NGError::ConfigurationConflict(
                "Displayed control target does not match the resolved device and channel".into(),
            ));
        }
        // Readers may control unrelated objects concurrently; configuration replaces the whole owner.
        let permit = self.gates.lock_for(channel_id).read_owned().await;
        let device = self
            .southward
            .get_device(device_id)
            .filter(|device| device.config.channel_id() == channel_id)
            .ok_or_else(|| {
                NGError::ConfigurationConflict("Device moved during resolution".into())
            })?;
        let channel = self
            .southward
            .get_channel(channel_id)
            .filter(|channel| channel.state.is_connected())
            .ok_or(NGError::ServiceUnavailable)?;
        if caller
            .expected_configuration_revision
            .is_some_and(|expected| expected != channel.configuration_revision)
        {
            return Err(NGError::ConfigurationConflict(
                "Control configuration revision changed".into(),
            ));
        }
        let activation =
            ng_gateway_repository::channel_configuration::ChannelConfigurationRepository::get(
                &self.db, channel_id,
            )
            .await
            .map_err(|error| {
                NGError::InvalidStateError(format!(
                    "Control activation evidence is unavailable: {error}"
                ))
            })?
            .ok_or_else(|| {
                NGError::ConfigurationConflict("Control channel has no activation evidence".into())
            })?;
        if activation.state != ng_gateway_models::domain::configuration::ConfigurationState::Active
            || activation.desired_revision_value()? != channel.configuration_revision
            || activation.applied_revision_value()? != Some(channel.configuration_revision)
        {
            return Err(NGError::ConfigurationConflict("The desired configuration must be fully active before a new control can be resolved".into()));
        }
        let driver_record = ng_gateway_repository::DriverRepository::find_by_id(
            &self.db,
            channel.config.driver_id(),
        )
        .await?
        .ok_or_else(|| {
            NGError::ConfigurationConflict("The control driver registration was removed".into())
        })?;
        let desired_artifact =
            ng_gateway_models::domain::driver::DriverArtifactIdentity::try_from(&driver_record)
                .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        if desired_artifact != channel.driver_artifact {
            return Err(NGError::ConfigurationConflict(
                "The active driver image differs from the verified registration".into(),
            ));
        }
        let generation = channel
            .ingress
            .generation()
            .map_err(|error| NGError::InvalidStateError(error.to_string()))?;
        let ingress = Arc::clone(&channel.ingress);
        let northward = Arc::clone(&self.northward);
        let source_cancel = source.as_ref().map(|source| source.control_cancellation());
        let check_authority: Arc<dyn Fn() -> DriverResult<()> + Send + Sync> =
            Arc::new(move || {
                if ingress
                    .generation()
                    .map_err(|error| DriverError::InvalidStateError(error.to_string()))?
                    != generation
                {
                    return Err(DriverError::InvalidStateError(
                        "Control association generation changed".into(),
                    ));
                }
                if source
                    .as_ref()
                    .is_some_and(|source| !northward.permits_device_control(source, device_id))
                {
                    return Err(DriverError::InvalidStateError(
                        "Application is no longer authorized for this device".into(),
                    ));
                }
                Ok(())
            });
        check_authority().map_err(driver_error)?;
        let (invocation, mut target_snapshot) = self.resolve_invocation(&request, device_id)?;
        let route = ControlAuthorityRepository::get_route(&self.db, device_id)
            .await
            .map_err(NGError::from)?
            .ok_or_else(|| {
                NGError::ConfigurationError(
                    "Verify the device's physical control authority and route before control"
                        .into(),
                )
            })?;
        let mut binding = device
            .driver
            .resolve_control_binding(
                route.authority_id,
                invocation.binding_request(device.config.as_ref()),
            )
            .map_err(driver_error)?
            .normalize(
                self.coordinator.capacity().max_footprints,
                usize::try_from(self.coordinator.capacity().max_binding_bytes)?,
            )
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        if ControlAuthorityRepository::requires_whole_authority(&self.db, route.authority_id)
            .await
            .map_err(NGError::from)?
        {
            // Different driver address spaces cannot prove physical disjointness without an alias model.
            binding.footprints =
                vec![ng_gateway_sdk::control_binding::ControlFootprint::WholeAuthority];
        }
        target_snapshot["driverArtifact"] = serde_json::to_value(&channel.driver_artifact)?;
        target_snapshot["association"] = json!({"configEpoch":generation.config_epoch.to_string(),"sessionEpoch":generation.session_epoch.to_string()});
        target_snapshot["deviceName"] = Value::String(device.config.device_name().into());
        target_snapshot["channelName"] = Value::String(channel.config.name().into());
        target_snapshot["channelId"] = Value::from(channel_id);
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or(NGError::Timeout(Duration::ZERO))?;
        let registration = ControlRegistration {
            session: caller
                .user
                .as_ref()
                .map(ng_gateway_models::authentication::ControlRegistrationSession::try_from)
                .transpose()?,
            operation_id: Uuid::new_v4(),
            principal: caller.principal,
            scope: caller.scope,
            idempotency_key: caller.idempotency_key,
            client_request,
            target_snapshot,
            channel_id,
            device_id,
            authority_binding_revision: route.revision,
            binding: binding.clone(),
            configuration_revision: channel.configuration_revision,
            deadline: Utc::now()
                + chrono::Duration::from_std(remaining)
                    .map_err(|error| NGError::ConfigurationError(error.to_string()))?,
        };
        let target = ControlTarget {
            channel_id,
            device_id,
            binding,
            authority_binding_revision: route.revision,
            configuration_revision: channel.configuration_revision,
            generation,
        };
        let is_point_write = matches!(invocation, Invocation::Point { .. });
        let io_metrics = self.southward.get_channel_metric_handles(channel_id);
        let control_metrics = match self
            .southward
            .metrics_hub
            .register_control_channel_metrics(channel_id, Arc::clone(&channel.driver_label))
        {
            Ok(metrics) => Some(metrics),
            Err(error) => {
                tracing::warn!(channel_id, %error, "Control metrics registration failed");
                None
            }
        };
        let driver = Arc::clone(&device.driver);
        let device = Arc::clone(&device.config);
        let execution_check = Arc::clone(&check_authority);
        self.coordinator
            .launch(
                ControlLaunch {
                    source_cancel: user_authority
                        .as_ref()
                        .map(|user| user.lease.cancellation.clone())
                        .or(source_cancel),
                    user_authority,
                    admission,
                    registration,
                    target,
                    deadline,
                    check_authority,
                },
                move |context| async move {
                    let configuration_guard = permit;
                    execution_check()?;
                    context.remaining()?;
                    let started = Instant::now();
                    let result = invocation.execute(driver, device, context).await;
                    let elapsed = started.elapsed();
                    let category = match &result {
                        Ok(
                            ControlOutcome::ServiceAccepted { .. }
                            | ControlOutcome::ProtocolSucceeded { .. },
                        ) => ControlResult::Success,
                        Err(DriverError::Timeout(_)) => ControlResult::Timeout,
                        _ => ControlResult::Fail,
                    };
                    if let Some(metrics) = &control_metrics {
                        if is_point_write {
                            metrics.inc_write_request(category);
                            metrics.observe_write_execute_seconds(category, elapsed.as_secs_f64());
                        } else {
                            metrics.inc_execute_request(category);
                            metrics.observe_execute_seconds(category, elapsed.as_secs_f64());
                        }
                    }
                    if let (Some(metrics), Ok(nanoseconds)) =
                        (&io_metrics, u64::try_from(elapsed.as_nanos()))
                    {
                        if result.is_ok() {
                            metrics.record_io_success(nanoseconds, elapsed.as_secs_f64());
                        } else {
                            metrics.record_io_failed(nanoseconds, elapsed.as_secs_f64());
                        }
                    }
                    drop(configuration_guard);
                    result
                },
            )
            .await
    }

    async fn resolve_device(&self, request: &ControlRequest) -> NGResult<i32> {
        match request {
            ControlRequest::PointWrite { point_id, .. } => self
                .southward
                .get_runtime_point(*point_id)
                .map(|point| point.device_id())
                .ok_or_else(|| NGError::ConfigurationError("Control point is unavailable".into())),
            ControlRequest::Action { action_id, .. } => {
                ActionRepository::find_by_id(&self.db, *action_id)
                    .await?
                    .map(|action| action.device_id)
                    .ok_or_else(|| {
                        NGError::ConfigurationError("Control action does not exist".into())
                    })
            }
            ControlRequest::DevicePointWrite {
                device_id,
                device_name,
                ..
            } => self.resolve_device_identity(*device_id, Some(device_name)),
            ControlRequest::DeviceAction {
                device_id,
                device_name,
                ..
            } => self.resolve_device_identity(*device_id, device_name.as_deref()),
        }
    }

    fn resolve_device_identity(
        &self,
        device_id: Option<i32>,
        device_name: Option<&str>,
    ) -> NGResult<i32> {
        let index = self.southward.runtime_index();
        let mut matches = index
            .devices
            .iter()
            .filter(|device| {
                device_id.is_none_or(|id| id == device.config.id())
                    && device_name.is_none_or(|name| name == device.config.device_name())
            })
            .map(|device| device.config.id());
        let first = matches.next();
        if let Some(first) = first
            .filter(|_| (device_id.is_some() || device_name.is_some()) && matches.next().is_none())
        {
            Ok(first)
        } else {
            Err(NGError::ConfigurationError(
                "Device target is absent, inconsistent or ambiguous".into(),
            ))
        }
    }

    fn resolve_invocation(
        &self,
        request: &ControlRequest,
        device_id: i32,
    ) -> NGResult<(Invocation, Value)> {
        match request {
            ControlRequest::PointWrite { point_id, value } => {
                self.resolve_point_invocation(*point_id, value, device_id)
            }
            ControlRequest::DevicePointWrite {
                point_key, value, ..
            } => {
                let points = self.southward.get_device_points(device_id);
                let mut matches = points.iter().filter(|point| point.key() == point_key);
                let point_id = matches
                    .next()
                    .ok_or_else(|| {
                        NGError::ConfigurationError("Control point key is unavailable".into())
                    })?
                    .id();
                if matches.next().is_some() {
                    return Err(NGError::ConfigurationError(
                        "Control point key is ambiguous".into(),
                    ));
                }
                self.resolve_point_invocation(point_id, value, device_id)
            }
            ControlRequest::Action { .. } | ControlRequest::DeviceAction { .. } => {
                let actions = self.southward.get_device_actions(device_id);
                let mut matches = actions.iter().filter(|action| match request {
                    ControlRequest::Action { action_id, .. } => action.id() == *action_id,
                    ControlRequest::DeviceAction { command, .. } => action.command() == command,
                    _ => false,
                });
                let action = matches.next().cloned().ok_or_else(|| {
                    NGError::ConfigurationError("Control action is unavailable".into())
                })?;
                if matches.next().is_some() {
                    return Err(NGError::ConfigurationError(
                        "Control command is ambiguous".into(),
                    ));
                }
                let params = match request {
                    ControlRequest::Action { params, .. } => Some(params),
                    ControlRequest::DeviceAction { params, .. } => params.as_ref(),
                    _ => None,
                };
                let maximum = usize::try_from(self.coordinator.capacity().max_request_bytes)?;
                let limits =
                    ActionInputLimits::new(self.coordinator.capacity().max_json_nodes, maximum)
                        .map_err(driver_error)?;
                let logical = ActionInputs::new(action.input_parameters(), params, limits)
                    .map_err(driver_error)?
                    .resolve()
                    .map_err(driver_error)?;
                let mut wire_values = Vec::with_capacity(logical.len());
                let mut wire_payload = 0usize;
                for (parameter, value) in &logical {
                    let wire = ValueCodec::logical_to_wire_value(
                        value,
                        parameter.logical_data_type(),
                        parameter.wire_data_type(),
                        parameter.transform(),
                    )
                    .map_err(driver_error)?;
                    // One conversion is bounded by its already admitted scalar source.
                    // Refuse aggregate variable ownership before retaining another value.
                    let bytes = match &wire {
                        NGValue::String(text) => text.len(),
                        NGValue::Binary(bytes) => bytes.len(),
                        _ => 0,
                    };
                    wire_payload = wire_payload
                        .checked_add(bytes)
                        .filter(|sum| *sum <= maximum)
                        .ok_or_else(|| {
                            NGError::ResourceExhausted("Resolved control wire payload bytes".into())
                        })?;
                    wire_values.push(wire);
                }
                let evidence = logical
                    .iter()
                    .zip(&wire_values)
                    .map(|((parameter, value), wire)| ParameterSnapshot {
                        key: parameter.key(),
                        logical_type: value.data_type(),
                        logical_value: value,
                        wire_type: wire.data_type(),
                        wire_value: wire,
                    })
                    .collect::<Vec<_>>();
                let snapshot = bounded_json(
                    &ActionSnapshot {
                        action_id: action.id(),
                        device_id,
                        action_name: action.name(),
                        command: action.command(),
                        parameters: &evidence,
                    },
                    self.coordinator.capacity().max_request_bytes,
                )?;
                let parameters = logical
                    .into_iter()
                    .zip(wire_values)
                    .map(|((parameter, _), wire)| (parameter, wire))
                    .collect();
                Ok((Invocation::Action { action, parameters }, snapshot))
            }
        }
    }

    fn resolve_point_invocation(
        &self,
        point_id: i32,
        value: &ControlValue,
        device_id: i32,
    ) -> NGResult<(Invocation, Value)> {
        let (meta, point) = self
            .southward
            .get_point_entry(point_id)
            .filter(|(meta, _)| meta.device_id == device_id)
            .ok_or_else(|| {
                NGError::ConfigurationConflict("Control point changed during resolution".into())
            })?;
        if !matches!(meta.access_mode, AccessMode::Write | AccessMode::ReadWrite) {
            return Err(NGError::ConfigurationError("Point is not writable".into()));
        }
        let value = match value {
            ControlValue::Json(value) => {
                NGValue::try_from_json_scalar(meta.logical_data_type(), value).ok_or_else(|| {
                    NGError::ConfigurationError(
                        "Value cannot be represented by the point type".into(),
                    )
                })?
            }
            ControlValue::Typed(value) => value.clone(),
        };
        validate_value(&value, point.as_ref())?;
        let wire_value = ValueCodec::logical_to_wire_value(
            &value,
            meta.logical_data_type(),
            point.wire_data_type(),
            point.transform(),
        )
        .map_err(driver_error)?;
        let snapshot = bounded_json(
            &PointSnapshot {
                point_id,
                device_id,
                point_key: &meta.point_key,
                point_name: &meta.point_name,
                device_name: &meta.device_name,
                value_type: value.data_type(),
                requested_value: &value,
                wire_type: wire_value.data_type(),
                wire_value: &wire_value,
            },
            self.coordinator.capacity().max_request_bytes,
        )?;
        Ok((
            Invocation::Point {
                point,
                value: wire_value,
            },
            snapshot,
        ))
    }

    /// Observation is read independently; it never changes a protocol execution result.
    pub(crate) async fn details(&self, id: Uuid) -> NGResult<Option<ControlOperationDetails>> {
        let Some((operation, events)) = self.coordinator.snapshot(id).await? else {
            return Ok(None);
        };
        let point_id = operation
            .target_snapshot
            .get("pointId")
            .and_then(Value::as_i64)
            .and_then(|value| i32::try_from(value).ok());
        let current_observation = point_id.and_then(|point_id| {
            // A later mapping must never be presented as feedback for this frozen target.
            // Configuration activation owns the writer; history remains readable while it works.
            let binding_guard = self
                .gates
                .lock_for(operation.channel_id)
                .try_read_owned()
                .ok()?;
            let channel = self.southward.get_channel(operation.channel_id)?;
            let expected_image = operation
                .target_snapshot
                .get("driverArtifact")?
                .get("checksum")?
                .as_str()?;
            if channel.configuration_revision != operation.configuration_revision
                || channel.driver_artifact.checksum != expected_image
            {
                return None;
            }
            let meta = self.southward.get_point_meta(point_id)?;
            if meta.channel_id != operation.channel_id || meta.device_id != operation.device_id {
                return None;
            }
            let snapshot = self.southward.get_device_snapshot(operation.device_id)?;
            let observation = [
                &snapshot.telemetry,
                &snapshot.client_attributes,
                &snapshot.shared_attributes,
                &snapshot.server_attributes,
            ]
            .into_iter()
            .find_map(|entries| entries.get(&point_id).map(|entry| entry.sample.clone()));
            drop(binding_guard);
            observation
        });
        Ok(Some(ControlOperationDetails {
            can_cancel: operation.cancellation.is_none()
                && operation.deadline > Utc::now()
                && operation
                    .state
                    .permits_operator_cancel(operation.phase, operation.phase_mask)
                && matches!(operation.binding.footprints.as_slice(), [ng_gateway_sdk::control_binding::ControlFootprint::Object { space, .. }] if space=="iec61850.mms.control")
                && self.coordinator.has_live_owner(id),
            operation,
            events,
            current_observation,
        }))
    }
}

/// Reject lossy bounds and non-finite input before any control claim is acquired.
fn validate_value(value: &NGValue, point: &dyn RuntimePoint) -> NGResult<()> {
    if !value.validate_datatype(point.logical_data_type()) {
        return Err(NGError::ConfigurationError(
            "Control point type mismatch".into(),
        ));
    }
    if matches!(value, NGValue::Float32(value) if !value.is_finite())
        || matches!(value, NGValue::Float64(value) if !value.is_finite())
    {
        return Err(NGError::ConfigurationError(
            "Non-finite control values are forbidden".into(),
        ));
    }
    if point.min_value().is_none() && point.max_value().is_none() {
        return Ok(());
    }
    if matches!(
        value,
        NGValue::Int128(_) | NGValue::Int64(_) | NGValue::UInt64(_)
    ) {
        return Err(NGError::ConfigurationError(
            "Wide integer controls cannot use floating-point bounds".into(),
        ));
    }
    let number =
        f64::try_from(value).map_err(|error| NGError::ConfigurationError(error.to_string()))?;
    if point
        .min_value()
        .is_some_and(|min| !min.is_finite() || number < min)
        || point
            .max_value()
            .is_some_and(|max| !max.is_finite() || number > max)
    {
        return Err(NGError::ConfigurationError(
            "Control value is outside its configured range".into(),
        ));
    }
    Ok(())
}

fn driver_error(error: DriverError) -> NGError {
    // Resolution validates intent before registration and before any physical send.
    // Keep denied inputs distinguishable from failures of the native execution path.
    match error {
        DriverError::ValidationError(message) | DriverError::ConfigurationError(message) => {
            NGError::ConfigurationError(message)
        }
        DriverError::ServiceUnavailable
        | DriverError::Unreachable(_)
        | DriverError::ShutdownIncomplete { .. } => NGError::ServiceUnavailable,
        DriverError::ResourceExhausted { resource } => NGError::ResourceExhausted(resource),
        DriverError::InvalidStateError(message) => NGError::ConfigurationConflict(message),
        other => NGError::DriverError(other.to_string()),
    }
}

/// A size-limited writer rejects oversized requests before allocating an unbounded JSON copy.
struct RequestBytes {
    bytes: Vec<u8>,
    limit: usize,
    exhausted: bool,
}
impl Write for RequestBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.exhausted = true;
            return Err(io::Error::other("Control request byte budget exceeded"));
        }
        let required = self.bytes.len() + bytes.len();
        if required > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(required)
                .min(self.limit);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(|error| {
                    self.exhausted = true;
                    io::Error::other(error)
                })?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn bounded_json(value: &impl Serialize, maximum: u64) -> NGResult<Value> {
    let mut writer = RequestBytes {
        bytes: Vec::new(),
        limit: usize::try_from(maximum)?,
        exhausted: false,
    };
    serde_json::to_writer(&mut writer, value).map_err(|error| {
        if writer.exhausted {
            NGError::ResourceExhausted("Control JSON bytes".into())
        } else {
            NGError::ConfigurationError(error.to_string())
        }
    })?;
    Ok(serde_json::from_slice(&writer.bytes)?)
}

/// Borrowed resolution evidence is admitted before JSON/native payload copies.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ParameterSnapshot<'a> {
    key: &'a str,
    logical_type: ng_gateway_sdk::southward::types::DataType,
    logical_value: &'a NGValue,
    wire_type: ng_gateway_sdk::southward::types::DataType,
    wire_value: &'a NGValue,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ActionSnapshot<'a> {
    action_id: i32,
    device_id: i32,
    action_name: &'a str,
    command: &'a str,
    parameters: &'a [ParameterSnapshot<'a>],
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PointSnapshot<'a> {
    point_id: i32,
    device_id: i32,
    point_key: &'a str,
    point_name: &'a str,
    device_name: &'a str,
    value_type: ng_gateway_sdk::southward::types::DataType,
    requested_value: &'a NGValue,
    wire_type: ng_gateway_sdk::southward::types::DataType,
    wire_value: &'a NGValue,
}

/// Borrow the request while encoding so budget checks precede copying variable payloads.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientIntent<'a> {
    expected_target: &'a ng_gateway_models::domain::control_request::ControlTargetExpectation,
    request: &'a ControlRequest,
    timeout_ms: Option<u64>,
    expected_configuration_revision: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::tests::Fixture;
    use dashmap::DashMap;
    use ng_gateway_common::metrics::NGMetricsHub;
    use ng_gateway_models::{
        domain::control_request::ControlTargetExpectation,
        settings::{ControlSettings, Southward},
    };
    use ng_gateway_sdk::control::ControlSendPhase;
    use std::error::Error;
    use tokio::sync::oneshot;

    #[test]
    fn typed_binary_intent_keeps_its_projection_and_original_json_quota() -> NGResult<()> {
        let expected_target = ControlTargetExpectation::default();
        let oversized = ControlRequest::PointWrite {
            point_id: 33,
            value: ControlValue::Typed(NGValue::Binary(vec![0xab; 1024 * 1024].into())),
        };
        let intent = ClientIntent {
            request: &oversized,
            timeout_ms: None,
            expected_configuration_revision: None,
            expected_target: &expected_target,
        };
        assert!(matches!(
            bounded_json(&intent, 65536),
            Err(NGError::ResourceExhausted(_))
        ));
        let request = ControlRequest::PointWrite {
            point_id: 33,
            value: ControlValue::Typed(NGValue::Binary(vec![0, 0xab, 0xff].into())),
        };
        let intent = ClientIntent {
            request: &request,
            ..intent
        };
        let projected = bounded_json(&intent, 65536)?;
        assert_eq!(projected["request"]["value"]["encoding"], "typed");
        assert_eq!(projected["request"]["value"]["value"], "00abff");
        Ok(())
    }

    #[test]
    fn borrowed_snapshot_keeps_projection_and_denies_logical_wire_expansion() -> NGResult<()> {
        let logical = NGValue::String(Arc::from("\0中文"));
        let wire = logical.clone();
        let parameters = [ParameterSnapshot {
            key: "text",
            logical_type: logical.data_type(),
            logical_value: &logical,
            wire_type: wire.data_type(),
            wire_value: &wire,
        }];
        let snapshot = ActionSnapshot {
            action_id: 7,
            device_id: 3,
            action_name: "Bounded action",
            command: "set",
            parameters: &parameters,
        };
        let expected = json!({"actionId":7,"deviceId":3,"actionName":"Bounded action",
            "command":"set","parameters":[{"key":"text","logicalType":logical.data_type(),
            "logicalValue":"\0中文","wireType":wire.data_type(),"wireValue":"\0中文"}]});
        let exact = u64::try_from(serde_json::to_vec(&expected)?.len())?;
        assert_eq!(bounded_json(&snapshot, exact)?, expected);
        assert!(matches!(
            bounded_json(&snapshot, exact - 1),
            Err(NGError::ResourceExhausted(_))
        ));
        let expanded = NGValue::String(Arc::from("x".repeat(48 * 1024)));
        let parameters = [ParameterSnapshot {
            key: "text",
            logical_type: expanded.data_type(),
            logical_value: &expanded,
            wire_type: expanded.data_type(),
            wire_value: &expanded,
        }];
        let snapshot = ActionSnapshot {
            parameters: &parameters,
            ..snapshot
        };
        assert!(matches!(
            bounded_json(&snapshot, 65536),
            Err(NGError::ResourceExhausted(_))
        ));
        Ok(())
    }

    #[test]
    fn request_writer_rejects_before_append_and_caps_growth() -> io::Result<()> {
        let mut writer = RequestBytes {
            bytes: Vec::new(),
            limit: 13,
            exhausted: false,
        };
        for _ in 0..13 {
            writer.write_all(b"x")?;
            assert!(writer.bytes.capacity() <= writer.limit);
        }
        assert!(writer.write_all(b"x").is_err());
        assert_eq!(writer.bytes, b"xxxxxxxxxxxxx");
        assert!(writer.exhausted);
        Ok(())
    }

    #[tokio::test]
    async fn duplicate_is_queryable_while_the_only_execution_slot_is_occupied_and_runtime_is_offline(
    ) -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::with_settings(ControlSettings {
            max_pending: 1,
            ..Default::default()
        })
        .await?;
        let metrics = Arc::new(NGMetricsHub::new()?);
        let southward = Arc::new(NGSouthwardManager::new(
            Arc::new(DashMap::new()),
            Arc::clone(&metrics),
            Arc::new(Southward::default()),
            Arc::new(ng_gateway_sdk::revocation::Unavailable),
            Arc::new(ng_gateway_sdk::engineering::Unavailable),
        )?);
        let northward = NGNorthwardManager::new(
            Arc::new(DashMap::new()),
            metrics,
            Arc::clone(&southward),
            fixture.database(),
            tokio::runtime::Handle::current(),
            Default::default(),
        )?;
        let auth_fixture = crate::auth::tests::Fixture::new().await?;
        let authority = Arc::clone(&auth_fixture.service);
        let runtime = ControlRuntime::new(
            authority,
            Arc::clone(&fixture.coordinator),
            fixture.database(),
            southward,
            northward,
            Arc::new(ChannelOperationGates::default()),
        );
        let request = ControlRequest::PointWrite {
            point_id: 33,
            value: ControlValue::Json(json!(true)),
        };
        let mut launch = fixture.launch("one-slot", false, Duration::from_secs(5));
        launch.registration.client_request = bounded_json(
            &ClientIntent {
                request: &request,
                timeout_ms: Some(5000),
                expected_configuration_revision: None,
                expected_target: &ControlTargetExpectation::default(),
            },
            65536,
        )?;
        let (release_tx, release_rx) = oneshot::channel();
        let operation = fixture
            .coordinator
            .launch(launch, |context| async move {
                context
                    .before_send(ControlSendPhase::ParameterWrite)
                    .await?;
                release_rx
                    .await
                    .map_err(|_| DriverError::ExecutionError("Fixture owner lost".into()))?;
                Ok(ControlOutcome::ServiceAccepted { response: None })
            })
            .await?;
        let caller = ControlCaller {
            user: None,
            principal: "app:1".into(),
            scope: "test".into(),
            idempotency_key: "one-slot".into(),
            timeout_ms: Some(5000),
            expected_configuration_revision: None,
            expected_target: ControlTargetExpectation::default(),
            received_at: Instant::now(),
        };
        let duplicate = runtime.submit(request, caller, None).await?;
        assert_eq!(duplicate.operation_id, operation.operation_id);
        assert_eq!(fixture.coordinator.status().active_operations, 1);
        release_tx
            .send(())
            .map_err(|_| "Fixture no longer owns execution")?;
        fixture.coordinator.shutdown().await?;
        auth_fixture.service.stop().await?;
        Ok(())
    }
}
