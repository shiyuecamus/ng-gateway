//! DNP3 southward data-plane handle.
//!
//! This is the **only** hot-path object published by the SDK supervision loop.
//! It provides downlink operations (actions + write point) and runtime delta application.
//!
//! Notes:
//! - DNP3 telemetry is primarily pushed by SOE callbacks (`Dnp3SoeHandler`) via `ingress`.
//! - `collect_data()` is a no-op for this driver (report-driven).

use super::types::{
    ControlCode as NgControlCode, Dnp3Action, Dnp3Channel, Dnp3CommandType, Dnp3ControlMode,
    Dnp3Parameter, Dnp3Point, Dnp3PointGroup,
};
use crate::{
    control::{
        self, classify_command, classify_command_error, classify_task_error, Dnp3ControlGate,
    },
    points::Points,
};
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use chrono::Utc;
use dnp3::{
    app::control::{
        CommandStatus, ControlCode as Dnp3ControlCode, Group12Var1, Group41Var1, Group41Var2,
        Group41Var3, Group41Var4,
    },
    master::{control::ControlOptions, AssociationHandle, CommandBuilder, CommandSupport as _},
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::binding::{ControlBinding, PhysicalAuthorityId},
    value::{data_type::DataType, NGValue, NGValueCastError},
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    collection::{
        compiled::CompiledProtocolPlan, output::CollectionOutput, plan::CollectionPlan,
        CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    ingress::SampleIngress,
    southward::{
        supervised::SouthwardHandle, types::AccessMode, validation::downcast_parameters,
        CollectItem, RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
};
use serde_json::json;
use std::{collections::HashSet, mem, sync::Arc};

fn parse_crob_control_code(value: &NGValue) -> DriverResult<Dnp3ControlCode> {
    let code_u8 = u8::try_from(value).map_err(|_| {
        DriverError::ValidationError(format!(
            "CROB control code out of range (0..=255): {:?}",
            value
        ))
    })?;

    let code = NgControlCode::try_from(code_u8).map_err(|e| {
        DriverError::ValidationError(format!(
            "Invalid CROB control code byte {code_u8:#04x}: {e}"
        ))
    })?;

    Ok(code.into())
}

pub(crate) fn build_crob_command(
    builder: &mut CommandBuilder,
    param: &Dnp3Parameter,
    value: &NGValue,
) -> DriverResult<()> {
    let code = parse_crob_control_code(value)?;

    let count = param.crob_count.unwrap_or(1);
    if count == 0 {
        return Err(DriverError::ValidationError(
            "CROB count must be >= 1".to_string(),
        ));
    }

    let on_time = param.crob_on_time_ms.unwrap_or(0);
    let off_time = param.crob_off_time_ms.unwrap_or(0);

    let crob = Group12Var1 {
        code,
        count,
        on_time,
        off_time,
        status: CommandStatus::Success,
    };
    builder.add_u16(crob, param.index);
    Ok(())
}

pub(crate) fn build_ao_command(
    builder: &mut CommandBuilder,
    param: &Dnp3Parameter,
    value: &NGValue,
) -> DriverResult<()> {
    match param.wire_data_type() {
        DataType::Int16 => {
            let value = i16::try_from(value).map_err(|e: NGValueCastError| {
                DriverError::ValidationError(format!(
                    "AnalogOutputCommand expects numeric value, got {:?}: {e}",
                    value.data_type()
                ))
            })?;
            let ao = Group41Var2 {
                value,
                status: CommandStatus::Success,
            };
            builder.add_u16(ao, param.index);
        }
        DataType::Int32 => {
            let value = i32::try_from(value).map_err(|e: NGValueCastError| {
                DriverError::ValidationError(format!(
                    "AnalogOutputCommand expects numeric value, got {:?}: {e}",
                    value.data_type()
                ))
            })?;
            let ao = Group41Var1 {
                value,
                status: CommandStatus::Success,
            };
            builder.add_u16(ao, param.index);
        }
        DataType::Float32 => {
            let value = f32::try_from(value).map_err(|e: NGValueCastError| {
                DriverError::ValidationError(format!(
                    "AnalogOutputCommand expects numeric value, got {:?}: {e}",
                    value.data_type()
                ))
            })?;
            let ao = Group41Var3 {
                value,
                status: CommandStatus::Success,
            };
            builder.add_u16(ao, param.index);
        }
        DataType::Float64 => {
            let value = f64::try_from(value).map_err(|e: NGValueCastError| {
                DriverError::ValidationError(format!(
                    "AnalogOutputCommand expects numeric value, got {:?}: {e}",
                    value.data_type()
                ))
            })?;
            let ao = Group41Var4 {
                value,
                status: CommandStatus::Success,
            };
            builder.add_u16(ao, param.index);
        }
        other => {
            return Err(DriverError::ExecutionError(format!(
                "Unsupported DataType for AnalogOutputCommand: {:?}",
                other
            )));
        }
    }

    Ok(())
}

/// DNP3 data-plane handle.
pub struct Dnp3Handle {
    pub inner: Arc<Dnp3Channel>,
    pub ingress: Arc<dyn SampleIngress>,
    association: ArcSwapOption<AssociationHandle>,
    pub(crate) points: Arc<Points>,
}

impl Dnp3Handle {
    /// Create a new handle from init context (no I/O).
    pub(crate) fn new(
        inner: Arc<Dnp3Channel>,
        ingress: Arc<dyn SampleIngress>,
        points: Arc<Points>,
    ) -> Self {
        Self {
            inner,
            ingress,
            association: ArcSwapOption::empty(),
            points,
        }
    }

    pub(crate) fn attach_association(&self, assoc: AssociationHandle) {
        self.association.store(Some(Arc::new(assoc)));
    }

    pub(crate) fn detach_association(&self) {
        self.association.store(None);
    }

    fn association(&self) -> DriverResult<AssociationHandle> {
        self.association
            .load()
            .as_ref()
            .map(|association| association.as_ref().clone())
            .ok_or(DriverError::ServiceUnavailable)
    }

    async fn submit_command(
        &self,
        builder: CommandBuilder,
        mode: Dnp3ControlMode,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        context.remaining()?;
        let mut association = self.association()?;
        let options = ControlOptions::new(
            context.deadline(),
            context.cancellation().clone(),
            Box::new(Dnp3ControlGate::new(context)),
        );
        match association
            .operate(mode.into(), builder.build(), options)
            .await
        {
            Ok(outcome) => Ok(classify_command(outcome)),
            Err(error) => classify_command_error(error),
        }
    }

    async fn submit_restart(
        &self,
        command: Dnp3CommandType,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        context.remaining()?;
        let mut association = self.association()?;
        let options = ControlOptions::new(
            context.deadline(),
            context.cancellation().clone(),
            Box::new(Dnp3ControlGate::new(context)),
        );
        let (function, result) = match command {
            Dnp3CommandType::WarmRestart => {
                ("WarmRestart", association.warm_restart(options).await)
            }
            Dnp3CommandType::ColdRestart => {
                ("ColdRestart", association.cold_restart(options).await)
            }
            _ => {
                return Err(DriverError::ValidationError(
                    "DNP3 restart command type is invalid".into(),
                ));
            }
        };
        let delay = match result {
            Ok(delay) => delay,
            Err(error) => return classify_task_error(error),
        };
        Ok(ControlOutcome::ServiceAccepted {
            response: Some(json!({
                "function": function,
                "restartDelayMs": delay.as_millis().to_string(),
            })),
        })
    }
}

#[derive(Debug)]
struct CompiledDnp3Plan {
    cache_key: CollectionPlanCacheKey,
    devices: Box<[(i32, Arc<str>)]>,
    lease: ByteLease,
}

impl CompiledProtocolPlan for CompiledDnp3Plan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

#[async_trait]
impl SouthwardHandle for Dnp3Handle {
    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        control::resolve(self.inner.config.remote_addr, authority_id, request)
    }

    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        Some(SessionCapabilities::static_default())
    }

    fn compile_collection_plan(
        &self,
        items: &[CollectItem],
        _expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        let mut devices = Vec::with_capacity(items.len());
        let mut retained = mem::size_of::<CompiledDnp3Plan>();
        for (device, _) in items {
            let name: Arc<str> = Arc::from(device.device_name());
            retained = retained
                .saturating_add(mem::size_of::<(i32, Arc<str>)>())
                .saturating_add(name.len());
            devices.push((device.id(), name));
        }
        let lease = budget.reserve(retained).ok_or(DriverError::DataAdmission)?;
        Ok(Arc::new(CompiledDnp3Plan {
            cache_key: plan_key,
            devices: devices.into_boxed_slice(),
            lease,
        }))
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let compiled = plan.downcast_ref::<CompiledDnp3Plan>().ok_or_else(|| {
            DriverError::ConfigurationError("Unexpected compiled DNP3 plan".into())
        })?;
        CollectionOutput::new(
            &context,
            compiled
                .devices
                .iter()
                .map(|(id, name)| (*id, name.as_ref())),
            0,
        )?
        .finish(Utc::now())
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

        let action = action
            .downcast_ref::<Dnp3Action>()
            .ok_or_else(|| DriverError::ConfigurationError("Not Dnp3Action".into()))?;
        let resolved = downcast_parameters::<Dnp3Parameter>(parameters)?;
        if resolved.is_empty() {
            return Err(DriverError::ValidationError(
                "DNP3 control has no parameters".into(),
            ));
        }
        if resolved.len() == 1
            && matches!(
                resolved[0].0.group,
                Dnp3CommandType::WarmRestart | Dnp3CommandType::ColdRestart
            )
        {
            return self.submit_restart(resolved[0].0.group, context).await;
        }
        let mut seen = HashSet::with_capacity(resolved.len());
        let mut mode = None;
        let mut builder = CommandBuilder::new();
        for (parameter, value) in &resolved {
            let current_mode = parameter.control_mode.ok_or_else(|| {
                DriverError::ValidationError("DNP3 output command has no controlMode".into())
            })?;
            if mode.is_some_and(|previous| previous != current_mode) {
                return Err(DriverError::ValidationError(
                    "DNP3 action mixes output control modes in one native batch".into(),
                ));
            }
            mode = Some(current_mode);
            if !seen.insert((parameter.group as u8, parameter.index)) {
                return Err(DriverError::ValidationError(format!(
                    "DNP3 action '{}' repeats group {} index {}",
                    action.name, parameter.group as u8, parameter.index
                )));
            }
            match parameter.group {
                Dnp3CommandType::CROB => build_crob_command(&mut builder, parameter, value)?,
                Dnp3CommandType::AnalogOutputCommand => {
                    build_ao_command(&mut builder, parameter, value)?
                }
                Dnp3CommandType::WarmRestart | Dnp3CommandType::ColdRestart => {
                    return Err(DriverError::ValidationError(
                        "DNP3 restart cannot be batched with output commands".into(),
                    ));
                }
            }
        }
        self.submit_command(
            builder,
            mode.ok_or_else(|| DriverError::ValidationError("DNP3 action has no mode".into()))?,
            context,
        )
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
            .downcast_ref::<Dnp3Point>()
            .ok_or(DriverError::ConfigurationError(
                "RuntimePoint is not Dnp3Point for Dnp3Handle".into(),
            ))?;

        if !matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite) {
            return Err(DriverError::ValidationError(
                "point is not writeable".to_string(),
            ));
        }

        let command_type = match point.group {
            Dnp3PointGroup::BinaryOutput => Dnp3CommandType::CROB,
            Dnp3PointGroup::AnalogOutput => Dnp3CommandType::AnalogOutputCommand,
            other => {
                return Err(DriverError::ConfigurationError(format!(
                    "DNP3 point group {:?} is not supported for write_point",
                    other
                )))
            }
        };

        if matches!(point.group, Dnp3PointGroup::BinaryOutput)
            && point.wire_data_type() != DataType::UInt8
        {
            return Err(DriverError::ValidationError(format!(
                "BinaryOutput WritePoint only supports UInt8 data_type (CROB control code), got {:?}",
                point.wire_data_type()
            )));
        }

        let param = Dnp3Parameter {
            name: point.name.clone(),
            key: point.key.clone(),
            data_type: point.wire_data_type(),
            required: true,
            default_value: None,
            max_value: point.max_value,
            min_value: point.min_value,
            transform: point.transform,
            group: command_type,
            index: point.index,
            control_mode: point.control_mode,
            crob_count: None,
            crob_on_time_ms: None,
            crob_off_time_ms: None,
        };

        let mut builder = CommandBuilder::new();
        match command_type {
            Dnp3CommandType::CROB => build_crob_command(&mut builder, &param, value)?,
            Dnp3CommandType::AnalogOutputCommand => build_ao_command(&mut builder, &param, value)?,
            _ => unreachable!(),
        };

        self.submit_command(
            builder,
            point.control_mode.ok_or_else(|| {
                DriverError::ValidationError("Writable DNP3 point has no controlMode".into())
            })?,
            context,
        )
        .await
    }
}
