//! SDK write admission and physical exclusion over pure original Modbus write values.

use crate::{
    layout::Layout,
    types::{
        Endianness, ModbusAction, ModbusDevice, ModbusFunctionCode, ModbusParameter, ModbusPoint,
    },
    value_codec,
    write::{Data, Memory, Write},
};
use ng_gateway_models::{
    control::binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    control::{ControlBindingRequest, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::{types::AccessMode, RuntimeParameter, RuntimePoint},
};
use std::sync::Arc;

pub(crate) fn resolve(
    authority_id: PhysicalAuthorityId,
    request: ControlBindingRequest<'_>,
    byte_order: Endianness,
    word_order: Endianness,
) -> DriverResult<ControlBinding> {
    let (device, plans) = match request {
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
                .downcast_ref::<ModbusDevice>()
                .ok_or_else(|| invalid("device is not Modbus"))?;
            let point = point
                .downcast_ref::<ModbusPoint>()
                .ok_or_else(|| invalid("point is not Modbus"))?;
            if point.device_id != device.id {
                return Err(invalid("point belongs to another device"));
            }
            (
                device,
                vec![prepare_point(point, value, byte_order, word_order)?],
            )
        }
        ControlBindingRequest::Action {
            device,
            action,
            parameters,
        } => {
            let device = device
                .downcast_ref::<ModbusDevice>()
                .ok_or_else(|| invalid("device is not Modbus"))?;
            let action = action
                .downcast_ref::<ModbusAction>()
                .ok_or_else(|| invalid("action is not Modbus"))?;
            if action.device_id != device.id {
                return Err(invalid("action belongs to another device"));
            }
            (device, prepare_action(parameters, byte_order, word_order)?)
        }
    };
    Ok(ControlBinding {
        authority_id,
        requires_termination: false,
        requires_release: false,
        footprints: footprints(device.slave_id, &plans)?,
    })
}

pub(crate) fn prepare_action(
    parameters: &[(Arc<dyn RuntimeParameter>, NGValue)],
    byte_order: Endianness,
    word_order: Endianness,
) -> DriverResult<Vec<Write>> {
    let layout = Layout {
        byte_order: byte_order.into(),
        word_order: word_order.into(),
    };
    parameters
        .iter()
        .map(|(parameter, value)| {
            let parameter = parameter
                .downcast_ref::<ModbusParameter>()
                .ok_or_else(|| invalid("parameter is not Modbus"))?;
            parameter.validate()?;
            prepare(
                parameter.function_code,
                parameter.address,
                parameter.quantity,
                parameter.data_type,
                value,
                layout,
            )
        })
        .collect()
}

pub(crate) fn prepare_point(
    point: &ModbusPoint,
    value: &NGValue,
    byte_order: Endianness,
    word_order: Endianness,
) -> DriverResult<Write> {
    point.validate()?;
    if !matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite) {
        return Err(invalid("point is not writeable"));
    }
    let function = match point.function_code {
        ModbusFunctionCode::ReadHoldingRegisters if point.quantity == 1 => {
            ModbusFunctionCode::WriteSingleRegister
        }
        ModbusFunctionCode::ReadHoldingRegisters => ModbusFunctionCode::WriteMultipleRegisters,
        ModbusFunctionCode::ReadCoils => ModbusFunctionCode::WriteSingleCoil,
        _ => return Err(invalid("input memory is read-only")),
    };
    prepare(
        function,
        point.address,
        point.quantity,
        point.wire_data_type(),
        value,
        Layout {
            byte_order: byte_order.into(),
            word_order: word_order.into(),
        },
    )
}

fn prepare(
    function: ModbusFunctionCode,
    address: u16,
    quantity: u16,
    wire: DataType,
    value: &NGValue,
    layout: Layout,
) -> DriverResult<Write> {
    if !value.validate_datatype(wire) {
        return Err(invalid(
            "already normalized wire value has another data type",
        ));
    }
    validate_variable_length(value, quantity)?;
    let data = match function {
        ModbusFunctionCode::WriteSingleCoil if quantity == 1 && wire == DataType::Boolean => {
            Data::Coil(bool::try_from(value).map_err(|error| invalid(&error.to_string()))?)
        }
        ModbusFunctionCode::WriteMultipleCoils if wire == DataType::Boolean => Data::Coils(vec![
                bool::try_from(value)
                    .map_err(|error| invalid(&error.to_string()))?;
                usize::from(quantity)
            ]),
        ModbusFunctionCode::WriteSingleRegister if quantity == 1 => {
            let words = value_codec::encode(value, wire, layout, quantity)?;
            let [word] = words.as_slice() else {
                return Err(invalid("single-register value has another native width"));
            };
            Data::Register(*word)
        }
        ModbusFunctionCode::WriteMultipleRegisters => {
            Data::Registers(value_codec::encode(value, wire, layout, quantity)?)
        }
        _ => {
            return Err(invalid(
                "write function, wire type and original quantity do not match",
            ))
        }
    };
    let write = Write { address, data };
    write.range().map_err(|error| invalid(&error.to_string()))?;
    Ok(write)
}

fn validate_variable_length(value: &NGValue, quantity: u16) -> DriverResult<()> {
    let length = match value {
        NGValue::String(value) => value.len(),
        NGValue::Binary(value) => value.len(),
        _ => return Ok(()),
    };
    if length > usize::from(quantity) * 2 {
        return Err(invalid(
            "value would be truncated to the configured register quantity",
        ));
    }
    Ok(())
}

pub(crate) fn footprints(unit: u8, plans: &[Write]) -> DriverResult<Vec<ControlFootprint>> {
    if unit == 0 {
        return Err(invalid(
            "broadcast unit has no complete single-authority footprint",
        ));
    }
    if plans.is_empty() {
        return Err(invalid("control has no writes"));
    }
    plans
        .iter()
        .map(|plan| {
            let range = plan.range().map_err(|error| invalid(&error.to_string()))?;
            let memory = match range.memory {
                Memory::Coils => "coils",
                Memory::HoldingRegisters => "holding-registers",
            };
            Ok(ControlFootprint::Range {
                space: format!("modbus:unit:{unit}:{memory}"),
                start: u64::from(range.start),
                end_exclusive: u64::from(range.end),
            })
        })
        .collect()
}

fn invalid(message: &str) -> DriverError {
    DriverError::ValidationError(format!("Modbus control: {message}"))
}

/// The native lease updates this evidence before and after each network request.
#[derive(Default)]
pub(crate) struct WriteProgress {
    pub total: usize,
    pub attempted: usize,
    pub accepted: usize,
    pub rejection: Option<String>,
}

impl WriteProgress {
    pub fn outcome(&self, reason: Option<String>) -> DriverResult<ControlOutcome> {
        let rejected = usize::from(self.rejection.is_some());
        let uncertain = self.attempted.saturating_sub(self.accepted + rejected);
        let evidence = serde_json::json!({"protocol":"modbus", "acceptedRequests":self.accepted,
            "rejectedRequests":rejected, "exception":self.rejection, "indeterminateRequests":uncertain,
            "notAttemptedRequests":self.total.saturating_sub(self.attempted),
            "ordering":"encoded-request-prefix"});
        if uncertain > 0 {
            Ok(ControlOutcome::Indeterminate {
                reason: reason.unwrap_or_else(|| "Modbus response was not confirmed".into()),
                evidence: Some(evidence),
            })
        } else if self.accepted > 0 && self.accepted < self.total {
            Ok(ControlOutcome::PartialServiceAcceptance { evidence })
        } else if rejected > 0 {
            Ok(ControlOutcome::ProtocolRejected { evidence })
        } else if self.accepted > 0 && self.accepted == self.total {
            Ok(ControlOutcome::ServiceAccepted {
                response: Some(evidence),
            })
        } else {
            Ok(ControlOutcome::NotSent {
                reason: reason.unwrap_or_else(|| {
                    "Modbus native owner proved zero physical write bytes".into()
                }),
                evidence,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_sdk::control::ControlOutcome;

    #[test]
    fn single_multiple_functions_alias_and_partial_ranges_overlap() -> DriverResult<()> {
        let single = Write {
            address: 10,
            data: Data::Register(1),
        };
        let multiple = Write {
            address: 10,
            data: Data::Registers(vec![1]),
        };
        assert_eq!(footprints(1, &[single])?, footprints(1, &[multiple])?);
        let first = footprints(
            1,
            &[Write {
                address: 10,
                data: Data::Registers(vec![1, 2]),
            }],
        )?;
        let second = footprints(
            1,
            &[Write {
                address: 11,
                data: Data::Register(1),
            }],
        )?;
        assert!(first[0].overlaps(&second[0]));
        assert!(footprints(
            0,
            &[Write {
                address: 10,
                data: Data::Register(1)
            }]
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn encoded_span_and_variable_value_truncation_fail_before_io() {
        assert!(footprints(
            1,
            &[Write {
                address: 65535,
                data: Data::Registers(vec![1, 2])
            }]
        )
        .is_err());
        assert!(validate_variable_length(&NGValue::String(Arc::from("too long")), 1).is_err());
    }

    #[test]
    fn definite_unsent_tail_is_partial_but_an_unconfirmed_attempt_is_unknown() -> DriverResult<()> {
        let mut progress = WriteProgress {
            total: 3,
            attempted: 1,
            accepted: 1,
            ..Default::default()
        };
        let outcome =
            progress.outcome(Some("deadline reached before creating next request".into()))?;
        assert!(
            matches!(outcome, ControlOutcome::PartialServiceAcceptance { evidence }
            if evidence["acceptedRequests"] == 1 && evidence["notAttemptedRequests"] == 2 && evidence["rejectedRequests"] == 0)
        );
        progress.attempted = 2;
        assert!(
            matches!(progress.outcome(Some("missing second response".into()))?,
            ControlOutcome::Indeterminate { evidence: Some(evidence), .. }
            if evidence["acceptedRequests"] == 1 && evidence["indeterminateRequests"] == 1 && evidence["notAttemptedRequests"] == 1)
        );
        Ok(())
    }
}
