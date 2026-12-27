//! Native outstation group/index exclusion; variations never create alias namespaces.

use crate::{
    handle::{build_ao_command, build_crob_command},
    types::{Dnp3Action, Dnp3CommandType, Dnp3Device, Dnp3Parameter, Dnp3Point, Dnp3PointGroup},
};
use dnp3::{
    app::{control::CommandStatus, FunctionCode},
    link::EndpointAddress,
    master::{
        control::{CommandItemStatus, CommandOutcome, ControlEvent, ControlGate},
        CommandBuilder, CommandError, TaskError,
    },
};
use ng_gateway_models::{
    control::{
        binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
        phase::ControlSendPhase,
    },
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::{types::AccessMode, RuntimePoint},
};
use serde_json::{json, Value};
use std::{future::Future, pin::Pin, time::Duration};

pub(crate) struct Dnp3ControlGate {
    context: ControlContext,
}

impl Dnp3ControlGate {
    pub(crate) fn new(context: ControlContext) -> Self {
        Self { context }
    }
}

impl ControlGate for Dnp3ControlGate {
    fn record(
        &mut self,
        event: ControlEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), TaskError>> + Send + '_>> {
        Box::pin(async move {
            let result = match event {
                ControlEvent::BeforeSend(function) => {
                    let phase = match function {
                        FunctionCode::Select => ControlSendPhase::Select,
                        FunctionCode::Operate => ControlSendPhase::Operate,
                        FunctionCode::DirectOperate
                        | FunctionCode::WarmRestart
                        | FunctionCode::ColdRestart => ControlSendPhase::Action,
                        _ => return Err(TaskError::ControlGateDenied),
                    };
                    self.context.before_send(phase).await
                }
                ControlEvent::Selected(outcome) => {
                    self.context.selected(command_evidence(&outcome)).await
                }
            };
            result.map_err(|error| {
                tracing::warn!(%error, "DNP3 durable control authorization failed");
                TaskError::ControlGateDenied
            })
        })
    }
}

fn command_evidence(outcome: &CommandOutcome) -> Value {
    json!({
        "function": format!("{:?}", outcome.function),
        "sequence": outcome.sequence,
        "iin1": outcome.iin.iin1.value,
        "iin2": outcome.iin.iin2.value,
        "items": command_items_evidence(&outcome.items),
    })
}

fn command_items_evidence(items: &[CommandItemStatus]) -> Vec<Value> {
    items
        .iter()
        .map(|item| {
            json!({
                "variation": format!("{:?}", item.variation),
                "index": item.index,
                "status": format!("{:?}", item.status),
            })
        })
        .collect()
}

pub(crate) fn classify_command(outcome: CommandOutcome) -> ControlOutcome {
    if outcome.items.is_empty() {
        return ControlOutcome::Indeterminate {
            reason: "DNP3 returned an empty correlated control response".into(),
            evidence: Some(command_evidence(&outcome)),
        };
    }
    let accepted = outcome
        .items
        .iter()
        .filter(|item| item.status == CommandStatus::Success)
        .count();
    let evidence = command_evidence(&outcome);
    if accepted == outcome.items.len() && outcome.iin.has_bad_request_error() {
        return ControlOutcome::Indeterminate {
            reason: "DNP3 response contains conflicting acceptance statuses and IIN2 rejection"
                .into(),
            evidence: Some(evidence),
        };
    }
    if outcome.function == FunctionCode::Select || accepted == 0 {
        ControlOutcome::ProtocolRejected { evidence }
    } else if accepted == outcome.items.len() {
        ControlOutcome::ServiceAccepted {
            response: Some(evidence),
        }
    } else {
        ControlOutcome::PartialServiceAcceptance { evidence }
    }
}

pub(crate) fn classify_command_error(error: CommandError) -> DriverResult<ControlOutcome> {
    match error {
        CommandError::Response {
            error,
            verified_items,
        } => Ok(ControlOutcome::Indeterminate {
            reason: format!("DNP3 control response was structurally invalid: {error}"),
            evidence: Some(json!({
                "verifiedItems": command_items_evidence(&verified_items),
            })),
        }),
        CommandError::Task(error) => classify_task_error(error),
    }
}

/// Preserve native rejection and uncertainty for output commands and restart services.
pub(crate) fn classify_task_error(error: TaskError) -> DriverResult<ControlOutcome> {
    match error {
        TaskError::RejectedByIin2(iin) => Ok(ControlOutcome::ProtocolRejected {
            evidence: json!({"iin1":iin.iin1.value,"iin2":iin.iin2.value}),
        }),
        TaskError::ControlInterrupted
        | TaskError::MalformedResponse(_)
        | TaskError::UnexpectedResponseHeaders
        | TaskError::MultiFragmentResponse => Ok(ControlOutcome::Indeterminate {
            reason: format!("DNP3 control has no complete correlated response: {error}"),
            evidence: None,
        }),
        TaskError::ControlExpiredBeforeSend => Err(DriverError::Timeout(Duration::ZERO)),
        error => Err(DriverError::ExecutionError(format!(
            "DNP3 control did not produce a correlated response: {error}"
        ))),
    }
}

pub(crate) fn resolve(
    outstation: u16,
    authority_id: PhysicalAuthorityId,
    request: ControlBindingRequest<'_>,
) -> DriverResult<ControlBinding> {
    EndpointAddress::try_new(outstation).map_err(|error| invalid(&error.to_string()))?;
    let footprints = match request {
        ControlBindingRequest::Method { .. } => {
            return Err(DriverError::CapabilityNotSupported {
                capability_id: "control.method".into(),
            })
        }
        ControlBindingRequest::Point {
            device,
            point,
            value,
        } => {
            let device = device
                .downcast_ref::<Dnp3Device>()
                .ok_or_else(|| invalid("device is not DNP3"))?;
            let point = point
                .downcast_ref::<Dnp3Point>()
                .ok_or_else(|| invalid("point is not DNP3"))?;
            if point.device_id != device.id {
                return Err(invalid("point belongs to another device"));
            }
            vec![footprint(outstation, &point_parameter(point)?, value)?]
        }
        ControlBindingRequest::Action {
            device,
            action,
            parameters,
        } => {
            let device = device
                .downcast_ref::<Dnp3Device>()
                .ok_or_else(|| invalid("device is not DNP3"))?;
            let action = action
                .downcast_ref::<Dnp3Action>()
                .ok_or_else(|| invalid("action is not DNP3"))?;
            if action.device_id != device.id || parameters.is_empty() {
                return Err(invalid("action has no complete device-local controls"));
            }
            parameters
                .iter()
                .map(|(parameter, value)| {
                    let parameter = parameter
                        .downcast_ref::<Dnp3Parameter>()
                        .ok_or_else(|| invalid("parameter is not DNP3"))?;
                    footprint(outstation, parameter, value)
                })
                .collect::<DriverResult<Vec<_>>>()?
        }
    };
    Ok(ControlBinding {
        authority_id,
        footprints,
        requires_termination: false,
        requires_release: false,
    })
}

pub(crate) fn point_parameter(point: &Dnp3Point) -> DriverResult<Dnp3Parameter> {
    if !matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite) {
        return Err(invalid("point is not writable"));
    }
    let group = match point.group {
        Dnp3PointGroup::BinaryOutput if point.wire_data_type() == DataType::UInt8 => {
            Dnp3CommandType::CROB
        }
        Dnp3PointGroup::AnalogOutput => Dnp3CommandType::AnalogOutputCommand,
        _ => {
            return Err(invalid(
                "point has no supported CROB/analog-output write mapping",
            ))
        }
    };
    if point.control_mode.is_none() {
        return Err(invalid("writable DNP3 point requires controlMode"));
    }
    Ok(Dnp3Parameter {
        name: point.name.clone(),
        key: point.key.clone(),
        data_type: point.wire_data_type(),
        required: true,
        default_value: None,
        min_value: point.min_value,
        max_value: point.max_value,
        transform: point.transform,
        group,
        index: point.index,
        control_mode: point.control_mode,
        crob_count: None,
        crob_on_time_ms: None,
        crob_off_time_ms: None,
    })
}

fn footprint(
    outstation: u16,
    parameter: &Dnp3Parameter,
    value: &NGValue,
) -> DriverResult<ControlFootprint> {
    if matches!(value, NGValue::Float32(value) if !value.is_finite())
        || matches!(value, NGValue::Float64(value) if !value.is_finite())
    {
        return Err(invalid("non-finite output command"));
    }
    let mut builder = CommandBuilder::new();
    let group = match parameter.group {
        Dnp3CommandType::CROB => {
            if parameter.control_mode.is_none() {
                return Err(invalid("CROB requires controlMode"));
            }
            build_crob_command(&mut builder, parameter, value)?;
            12
        }
        Dnp3CommandType::AnalogOutputCommand => {
            if parameter.control_mode.is_none() {
                return Err(invalid("analog output requires controlMode"));
            }
            build_ao_command(&mut builder, parameter, value)?;
            41
        }
        Dnp3CommandType::WarmRestart | Dnp3CommandType::ColdRestart => {
            if parameter.control_mode.is_some() {
                return Err(invalid("restart has no output controlMode"));
            }
            if !matches!(value, NGValue::Boolean(true)) {
                return Err(invalid(
                    "restart requires an explicit Boolean true confirmation value",
                ));
            }
            return Ok(ControlFootprint::WholeAuthority);
        }
    };
    Ok(ControlFootprint::Range {
        space: format!("dnp3:outstation:{outstation}:group:{group}:index"),
        start: u64::from(parameter.index),
        end_exclusive: u64::from(parameter.index) + 1,
    })
}

fn invalid(message: &str) -> DriverError {
    DriverError::ValidationError(format!("DNP3 control: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Dnp3ControlMode;
    use dnp3::{
        app::{Iin, Iin1, Iin2, Variation},
        master::control::{CommandItemStatus, CommandOutcome},
    };
    use ng_gateway_sdk::{
        admission::{ByteBudget, ByteLease, DataLease},
        allocation::Shared,
        control::{ControlIdentity, ControlProgress, ControlTarget, ProtocolCompletion},
        ingress::IngressGeneration,
        transform::Transform,
    };
    use serde_json::Value as SerdeJsonValue;

    use std::{error::Error as StdError, sync::Arc, time::Instant};
    use tokio::sync::Mutex;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    #[derive(Default)]
    struct Journal {
        phases: Mutex<Vec<ControlSendPhase>>,
        selections: Mutex<Vec<Value>>,
    }

    #[async_trait::async_trait]
    impl ControlProgress for Journal {
        async fn validate_completion_evidence(&self, _: SerdeJsonValue) -> DriverResult<()> {
            Err(DriverError::ValidationError(
                "unexpected audit-budget preflight".into(),
            ))
        }
        async fn record_dispatch(&self, phase: ControlSendPhase) -> DriverResult<()> {
            self.phases.lock().await.push(phase);
            Ok(())
        }

        async fn record_selected(&self, evidence: Value) -> DriverResult<()> {
            self.selections.lock().await.push(evidence);
            Ok(())
        }

        async fn record_awaiting_termination(&self, _: Value) -> DriverResult<()> {
            Err(DriverError::ValidationError(
                "unexpected DNP3 termination phase".into(),
            ))
        }

        async fn record_termination(&self, _: ProtocolCompletion, _: Value) -> DriverResult<()> {
            Err(DriverError::ValidationError(
                "unexpected DNP3 termination result".into(),
            ))
        }
        async fn record_release_pending(&self, _: ControlOutcome) -> DriverResult<()> {
            Err(DriverError::ValidationError(
                "DNP3 selection has no operate-many release".into(),
            ))
        }
        async fn record_selection_released(&self, _: Value) -> DriverResult<()> {
            Err(DriverError::ValidationError(
                "DNP3 selection has no IEC Cancel response".into(),
            ))
        }

        async fn record_selection_cancelled(&self, evidence: Value) -> DriverResult<()> {
            drop(evidence);
            Err(DriverError::ValidationError(
                "DNP3 selection has no IEC Cancel response".into(),
            ))
        }
    }

    fn outcome(function: FunctionCode, statuses: &[CommandStatus]) -> CommandOutcome {
        CommandOutcome {
            function,
            sequence: 7,
            iin: Iin::default(),
            items: statuses
                .iter()
                .enumerate()
                .map(|(index, status)| CommandItemStatus {
                    variation: Variation::Group12Var1,
                    index: index as u16,
                    status: *status,
                })
                .collect(),
        }
    }

    #[test]
    fn correlated_command_statuses_keep_acceptance_and_rejection_distinct() {
        assert!(matches!(
            classify_command(outcome(
                FunctionCode::Operate,
                &[CommandStatus::Success, CommandStatus::Success]
            )),
            ControlOutcome::ServiceAccepted { .. }
        ));
        assert!(matches!(
            classify_command(outcome(
                FunctionCode::Operate,
                &[CommandStatus::Success, CommandStatus::HardwareError]
            )),
            ControlOutcome::PartialServiceAcceptance { .. }
        ));
        assert!(matches!(
            classify_command(outcome(
                FunctionCode::Select,
                &[CommandStatus::HardwareError]
            )),
            ControlOutcome::ProtocolRejected { .. }
        ));
        assert!(matches!(
            classify_command(outcome(FunctionCode::Operate, &[])),
            ControlOutcome::Indeterminate { .. }
        ));
        let mut conflict = outcome(FunctionCode::Select, &[CommandStatus::Success]);
        conflict.iin.iin2 = Iin2::PARAMETER_ERROR;
        assert!(matches!(
            classify_command(conflict),
            ControlOutcome::Indeterminate { .. }
        ));
        let mut partial = outcome(
            FunctionCode::DirectOperate,
            &[CommandStatus::Success, CommandStatus::NotSupported],
        );
        partial.iin.iin2 = Iin2::PARAMETER_ERROR;
        assert!(matches!(
            classify_command(partial),
            ControlOutcome::PartialServiceAcceptance { .. }
        ));
    }

    #[test]
    fn definitive_iin_rejection_and_interrupted_native_services_remain_distinct() -> DriverResult<()>
    {
        let iin = Iin::new(Iin1::default(), Iin2::PARAMETER_ERROR);
        assert!(matches!(
            classify_task_error(TaskError::RejectedByIin2(iin))?,
            ControlOutcome::ProtocolRejected { .. }
        ));
        assert!(matches!(
            classify_task_error(TaskError::ControlInterrupted)?,
            ControlOutcome::Indeterminate { .. }
        ));
        assert!(matches!(
            classify_task_error(TaskError::ControlExpiredBeforeSend),
            Err(DriverError::Timeout(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn select_and_operate_need_separate_durable_host_grants() -> Result<(), Box<dyn StdError>>
    {
        let operation_id = Uuid::new_v4();
        let journal = Arc::new(Journal::default());
        // This standalone fixture owns its receiving domain; it is not a host identity witness.
        let fixture_original = ByteBudget::try_new(1024 * 1024)?;
        let receiving = Shared::try_new(&fixture_original, || {
            DataLease::from(ByteLease::new(fixture_original.clone()))
        })?;
        let context = ControlContext::new(
            ControlIdentity {
                operation_id,
                principal: Arc::from("test-operator"),
                scope: Arc::from("test-dnp3"),
                idempotency_key: Arc::from(operation_id.to_string()),
            },
            ControlTarget {
                channel_id: 1,
                device_id: 2,
                binding: ControlBinding {
                    authority_id: PhysicalAuthorityId::try_from(Uuid::from_u128(1))?,
                    footprints: vec![ControlFootprint::WholeAuthority],
                    requires_termination: false,
                    requires_release: false,
                },
                authority_binding_revision: 1,
                configuration_revision: 1,
                generation: IngressGeneration {
                    config_epoch: 1,
                    session_epoch: 1,
                },
            },
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new(),
            Arc::clone(&journal) as Arc<dyn ControlProgress>,
            receiving,
        );
        let mut gate = Dnp3ControlGate::new(context);
        gate.record(ControlEvent::BeforeSend(FunctionCode::Select))
            .await?;
        gate.record(ControlEvent::Selected(outcome(
            FunctionCode::Select,
            &[CommandStatus::Success],
        )))
        .await?;
        gate.record(ControlEvent::BeforeSend(FunctionCode::Operate))
            .await?;
        assert_eq!(
            *journal.phases.lock().await,
            vec![ControlSendPhase::Select, ControlSendPhase::Operate]
        );
        assert_eq!(journal.selections.lock().await.len(), 1);
        Ok(())
    }

    fn parameter(data_type: DataType) -> Dnp3Parameter {
        Dnp3Parameter {
            name: "display".into(),
            key: "mutable".into(),
            data_type,
            required: true,
            default_value: None,
            max_value: None,
            min_value: None,
            transform: Transform::default(),
            group: Dnp3CommandType::AnalogOutputCommand,
            index: 9,
            control_mode: Some(Dnp3ControlMode::SelectBeforeOperate),
            crob_count: None,
            crob_on_time_ms: None,
            crob_off_time_ms: None,
        }
    }

    #[test]
    fn analog_variations_alias_one_native_output_and_restarts_cover_the_authority(
    ) -> DriverResult<()> {
        let integer = footprint(1024, &parameter(DataType::Int16), &NGValue::Int16(1))?;
        let float = footprint(1024, &parameter(DataType::Float64), &NGValue::Float64(1.0))?;
        assert_eq!(integer, float);
        assert!(!integer.overlaps(&footprint(
            1025,
            &parameter(DataType::Int16),
            &NGValue::Int16(1)
        )?));
        let mut restart = parameter(DataType::Int16);
        restart.group = Dnp3CommandType::WarmRestart;
        restart.control_mode = None;
        assert!(integer.overlaps(&footprint(1024, &restart, &NGValue::Boolean(true))?));
        assert!(footprint(1024, &restart, &NGValue::Boolean(false)).is_err());
        assert!(footprint(
            1024,
            &parameter(DataType::Float64),
            &NGValue::Float64(f64::NAN)
        )
        .is_err());
        Ok(())
    }
}
