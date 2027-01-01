//! Native outstation group/index exclusion; variations never create alias namespaces.

use crate::types::{
    Command, ControlCode, Dnp3Action, Dnp3Device, Dnp3Parameter, Dnp3Point, Dnp3PointGroup, Output,
    OutputCommand,
};
use dnp3::{
    app::{
        control::{CommandStatus, Group12Var1, Group41Var1, Group41Var2, Group41Var3, Group41Var4},
        FunctionCode,
    },
    link::EndpointAddress,
    master::{
        control::{CommandItemStatus, CommandOutcome, ControlEvent, ControlGate},
        CommandBuilder, CommandError, CommandSupport as _, TaskError,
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
    control::{self, ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::{types::AccessMode, RuntimeParameter, RuntimePoint},
};
use serde_json::{json, Value};
use std::{future::Future, pin::Pin, time::Duration};

pub(crate) struct Dnp3ControlGate {
    context: ControlContext,
    direct: ControlSendPhase,
}

impl Dnp3ControlGate {
    pub(crate) fn new(context: ControlContext, direct: ControlSendPhase) -> Self {
        Self { context, direct }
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
                        FunctionCode::DirectOperate => self.direct,
                        FunctionCode::WarmRestart | FunctionCode::ColdRestart => {
                            ControlSendPhase::Action
                        }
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

/// The partial-response evidence retains only verified original positions.
pub(crate) fn command_bound(count: usize) -> Value {
    let item = json!({"variation":"x".repeat(48),"index":u16::MAX,"status":"x".repeat(48)});
    json!({"function":"DirectOperate","sequence":u8::MAX,
        "iin1":u8::MAX,"iin2":u8::MAX,"verifiedItems":vec![item; count]})
}

pub(crate) fn restart_bound() -> Value {
    json!({"function":"ColdRestart","restartDelayMs":u128::MAX.to_string(),
        "iin1":u8::MAX,"iin2":u8::MAX})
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
            reason: control::control_diagnostic(format!(
                "DNP3 control response was structurally invalid: {error}"
            )),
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
            reason: control::control_diagnostic(format!(
                "DNP3 control has no complete correlated response: {error}"
            )),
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
            let output = point.output()?;
            vec![output
                .encode(point.wire_data_type(), value)?
                .footprint(outstation, point.index)]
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

impl Dnp3Point {
    /// Status points never acquire a write capability from their group number.
    pub(crate) fn output(&self) -> DriverResult<OutputCommand> {
        match (self.group, self.access_mode, self.command) {
            (
                Dnp3PointGroup::BinaryOutput,
                AccessMode::Write,
                Some(
                    cmd @ OutputCommand {
                        output: Output::Relay(_),
                        ..
                    },
                ),
            )
            | (
                Dnp3PointGroup::AnalogOutput,
                AccessMode::Write | AccessMode::ReadWrite,
                Some(
                    cmd @ OutputCommand {
                        output: Output::Analog,
                        ..
                    },
                ),
            ) => Ok(cmd),
            _ => Err(invalid("point has no active output command")),
        }
    }
}

/// The actual variation owns both the footprint and the wire encoding.
pub(crate) enum OutputValue {
    Relay(Group12Var1),
    I32(Group41Var1),
    I16(Group41Var2),
    F32(Group41Var3),
    F64(Group41Var4),
}

impl OutputCommand {
    pub(crate) fn encode(self, ty: DataType, value: &NGValue) -> DriverResult<OutputValue> {
        if value.data_type() != ty {
            return Err(invalid(
                "output value does not match its declared wire type",
            ));
        }
        let status = CommandStatus::Success;
        Ok(match (self.output, value) {
            (Output::Relay(timing), NGValue::UInt8(code)) => OutputValue::Relay(Group12Var1 {
                code: ControlCode::try_from(*code)
                    .map_err(|_| invalid("invalid CROB control code"))?
                    .into(),
                count: timing.count.get(),
                on_time: timing.on_time_ms,
                off_time: timing.off_time_ms,
                status,
            }),
            (Output::Analog, NGValue::Int32(n)) => {
                OutputValue::I32(Group41Var1 { value: *n, status })
            }
            (Output::Analog, NGValue::Int16(n)) => {
                OutputValue::I16(Group41Var2 { value: *n, status })
            }
            (Output::Analog, NGValue::Float32(n)) if n.is_finite() => {
                OutputValue::F32(Group41Var3 { value: *n, status })
            }
            (Output::Analog, NGValue::Float64(n)) if n.is_finite() => {
                OutputValue::F64(Group41Var4 { value: *n, status })
            }
            _ => return Err(invalid("unsupported or non-finite DNP3 output value")),
        })
    }
}

impl OutputValue {
    pub(crate) fn append(self, builder: &mut CommandBuilder, index: u16) {
        match self {
            Self::Relay(v) => {
                builder.add_u16(v, index);
            }
            Self::I32(v) => {
                builder.add_u16(v, index);
            }
            Self::I16(v) => {
                builder.add_u16(v, index);
            }
            Self::F32(v) => {
                builder.add_u16(v, index);
            }
            Self::F64(v) => {
                builder.add_u16(v, index);
            }
        }
    }
    fn footprint(&self, outstation: u16, index: u16) -> ControlFootprint {
        let group = if matches!(self, Self::Relay(_)) {
            12
        } else {
            41
        };
        ControlFootprint::Range {
            space: format!("dnp3:outstation:{outstation}:group:{group}:index"),
            start: u64::from(index),
            end_exclusive: u64::from(index) + 1,
        }
    }
}

fn footprint(
    outstation: u16,
    parameter: &Dnp3Parameter,
    value: &NGValue,
) -> DriverResult<ControlFootprint> {
    match parameter.command {
        Command::Output(command) => Ok(command
            .encode(parameter.wire_data_type(), value)?
            .footprint(outstation, parameter.index)),
        Command::WarmRestart | Command::ColdRestart if matches!(value, NGValue::Boolean(true)) => {
            Ok(ControlFootprint::WholeAuthority)
        }
        _ => Err(invalid(
            "restart requires an explicit Boolean true confirmation value",
        )),
    }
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
    use ng_gateway_models::{
        generation::{ConfigEpoch, SessionEpoch},
        identity::OperationId,
    };
    use ng_gateway_sdk::{
        admission::{ByteBudget, ByteLease, DataLease},
        allocation::Shared,
        control::{ControlIdentity, ControlProgress, ControlTarget, ProtocolCompletion},
        ingress::IngressGeneration,
        transform::Transform,
    };
    use ng_gateway_test_support::control_context::assert_batch_fits;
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
    fn command_and_restart_bounds_cover_statuses_and_lost_responses() -> DriverResult<()> {
        for function in [
            FunctionCode::Select,
            FunctionCode::Operate,
            FunctionCode::DirectOperate,
        ] {
            let mut report = outcome(
                function,
                &[CommandStatus::Success, CommandStatus::HardwareError],
            );
            report.items[1].index = u16::MAX;
            assert_batch_fits(command_bound(report.items.len()), &classify_command(report));
        }
        for function in [FunctionCode::WarmRestart, FunctionCode::ColdRestart] {
            let result = ControlOutcome::ServiceAccepted {
                response: Some(
                    json!({"function":format!("{function:?}"),"restartDelayMs":Duration::MAX.as_millis().to_string()}),
                ),
            };
            assert_batch_fits(restart_bound(), &result);
        }
        assert_batch_fits(
            restart_bound(),
            &classify_task_error(TaskError::ControlInterrupted)?,
        );
        Ok(())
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
        let operation_id = OperationId::try_from(Uuid::new_v4()).expect("fixture operation");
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
                idempotency_key: operation_id.to_string().parse().expect("fixture key"),
            },
            ControlTarget {
                channel_id: 1i32.try_into().expect("valid fixture channel_id"),
                device_id: 2i32.try_into().expect("valid fixture device_id"),
                binding: ControlBinding {
                    authority_id: PhysicalAuthorityId::try_from(Uuid::from_u128(1))?,
                    footprints: vec![ControlFootprint::WholeAuthority],
                    requires_termination: false,
                    requires_release: false,
                },
                authority_binding_revision: 1u64
                    .try_into()
                    .expect("valid fixture authority_binding_revision"),
                configuration_revision: 1u64
                    .try_into()
                    .expect("valid fixture configuration_revision"),
                generation: IngressGeneration {
                    config_epoch: ConfigEpoch::initial(),
                    session_epoch: SessionEpoch::initial(),
                },
            },
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new(),
            Arc::clone(&journal) as Arc<dyn ControlProgress>,
            receiving,
        );
        let mut gate = Dnp3ControlGate::new(context, ControlSendPhase::Action);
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
            index: 9,
            command: Command::Output(OutputCommand {
                mode: Dnp3ControlMode::SelectBeforeOperate,
                output: Output::Analog,
            }),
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
        restart.command = Command::WarmRestart;
        restart.data_type = DataType::Boolean;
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
