//! DNP3 southward data-plane handle.
//!
//! This is the **only** hot-path object published by the SDK supervision loop.
//! It provides downlink operations (actions + write point) and runtime delta application.
//!
//! Notes:
//! - DNP3 telemetry is primarily pushed by SOE callbacks (`Dnp3SoeHandler`) via `ingress`.
//! - `collect_data()` is a no-op for this driver (report-driven).

use super::types::{
    Command, Dnp3Action, Dnp3Channel, Dnp3ControlMode, Dnp3Parameter, Dnp3Point, Output,
};
use crate::{
    control::{
        self, classify_command, classify_command_error, classify_task_error, Dnp3ControlGate,
    },
    points::Points,
};
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use dnp3::master::{control::ControlOptions, AssociationHandle, CommandBuilder};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        phase::ControlSendPhase,
    },
    value::NGValue,
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{
        compiled::{CompiledProtocolPlan, EmptyProtocolPlan},
        plan::CollectionPlan,
        CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    ingress::SampleIngress,
    southward::{
        supervised::SouthwardHandle, validation::downcast_parameters, CollectItem, RuntimeAction,
        RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
};
use serde_json::json;
use std::{collections::HashSet, sync::Arc};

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
        count: usize,
        direct: ControlSendPhase,
        mode: Dnp3ControlMode,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        context.remaining()?;
        let mut association = self.association()?;
        context
            .preflight_batch(control::command_bound(count))
            .await?;
        let options = ControlOptions::new(
            context.deadline(),
            context.cancellation().clone(),
            Box::new(Dnp3ControlGate::new(context, direct)),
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
        command: Command,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        context.remaining()?;
        let mut association = self.association()?;
        context.preflight_batch(control::restart_bound()).await?;
        let options = ControlOptions::new(
            context.deadline(),
            context.cancellation().clone(),
            Box::new(Dnp3ControlGate::new(context, ControlSendPhase::Action)),
        );
        let (function, result) = match command {
            Command::WarmRestart => ("WarmRestart", association.warm_restart(options).await),
            Command::ColdRestart => ("ColdRestart", association.cold_restart(options).await),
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
        _: &[CollectItem],
        _expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        Ok(EmptyProtocolPlan::try_new(plan_key, budget).ok_or(DriverError::DataAdmission)?)
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        plan.downcast_ref::<EmptyProtocolPlan>()
            .ok_or_else(|| DriverError::ConfigurationError("Unexpected compiled DNP3 plan".into()))?
            .finish(context)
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
                resolved[0].0.command,
                Command::WarmRestart | Command::ColdRestart
            )
        {
            return self.submit_restart(resolved[0].0.command, context).await;
        }
        let mut seen = HashSet::with_capacity(resolved.len());
        let mut mode = None;
        let mut builder = CommandBuilder::new();
        for (parameter, value) in &resolved {
            let Command::Output(command) = parameter.command else {
                return Err(DriverError::ValidationError(
                    "DNP3 restart cannot be batched with output commands".into(),
                ));
            };
            if mode
                .replace(command.mode)
                .is_some_and(|previous| previous != command.mode)
            {
                return Err(DriverError::ValidationError(
                    "DNP3 action mixes output control modes in one native batch".into(),
                ));
            }
            if !seen.insert((matches!(command.output, Output::Analog), parameter.index)) {
                return Err(DriverError::ValidationError(format!(
                    "DNP3 action '{}' repeats index {}",
                    action.name, parameter.index
                )));
            }
            command
                .encode(parameter.wire_data_type(), value)?
                .append(&mut builder, parameter.index);
        }
        self.submit_command(
            builder,
            resolved.len(),
            ControlSendPhase::Action,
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

        let point = point
            .downcast_ref::<Dnp3Point>()
            .ok_or(DriverError::ConfigurationError(
                "RuntimePoint is not Dnp3Point for Dnp3Handle".into(),
            ))?;

        let command = point.output()?;
        let mut builder = CommandBuilder::new();
        command
            .encode(point.wire_data_type(), value)?
            .append(&mut builder, point.index);
        self.submit_command(
            builder,
            1,
            ControlSendPhase::ParameterWrite,
            command.mode,
            context,
        )
        .await
    }
}
