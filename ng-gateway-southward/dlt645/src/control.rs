//! Pure scope for addressed DL/T 645 writes; broadcasts and route changes fail closed.

use ng_proto_dlt645::{address::Address, di::Di};
use serde_json::Value;

use crate::{
    handle::Dl645Handle,
    types::{
        Dl645Action, Dl645Device, Dl645FunctionCode, Dl645Parameter, Dl645Point, Dl645Version,
    },
};
use ng_gateway_models::control::binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId};
use ng_gateway_sdk::{
    control::{self, ControlBindingRequest, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::{types::AccessMode, RuntimePoint},
};

pub(crate) fn resolve(
    handle: &Dl645Handle,
    version: Dl645Version,
    authority_id: PhysicalAuthorityId,
    request: ControlBindingRequest<'_>,
) -> DriverResult<ControlBinding> {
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
                .downcast_ref::<Dl645Device>()
                .ok_or_else(|| invalid("device is not DL/T645"))?;
            let point = point
                .downcast_ref::<Dl645Point>()
                .ok_or_else(|| invalid("point is not DL/T645"))?;
            validate_address(device.address)?;
            if point.device_id != device.id {
                return Err(invalid("point belongs to another device"));
            }
            let parameter = point_parameter(point)?;
            let footprint = footprint(version, &parameter)?;
            handle.prepare_control(&parameter, value, device.address, device.security)?;
            vec![footprint]
        }
        ControlBindingRequest::Action {
            device,
            action,
            parameters,
        } => {
            let device = device
                .downcast_ref::<Dl645Device>()
                .ok_or_else(|| invalid("device is not DL/T645"))?;
            let action = action
                .downcast_ref::<Dl645Action>()
                .ok_or_else(|| invalid("action is not DL/T645"))?;
            validate_address(device.address)?;
            if action.device_id != device.id || parameters.is_empty() {
                return Err(invalid("action has no complete addressed write plan"));
            }
            let security = device.security;
            parameters
                .iter()
                .map(|(parameter, value)| {
                    let parameter = parameter
                        .downcast_ref::<Dl645Parameter>()
                        .ok_or_else(|| invalid("parameter is not DL/T645"))?;
                    let footprint = footprint(version, parameter)?;
                    handle.prepare_control(parameter, value, device.address, security)?;
                    Ok(footprint)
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

pub(crate) fn point_parameter(point: &Dl645Point) -> DriverResult<Dl645Parameter> {
    if !matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite) {
        return Err(invalid("point is not writable"));
    }
    Ok(Dl645Parameter {
        name: point.name.clone(),
        key: point.key.clone(),
        data_type: point.wire_data_type(),
        required: true,
        default_value: None,
        max_value: point.max_value,
        min_value: point.min_value,
        bcd: point.bcd.clone(),
        function_code: Dl645FunctionCode::WriteData,
        di: Some(point.di),
        transform: point.transform,
    })
}

fn validate_address(address: Address) -> DriverResult<()> {
    if !address.is_unicast() {
        return Err(invalid(
            "broadcast or wildcard meter address has no verified single-authority scope",
        ));
    }
    Ok(())
}

fn footprint(version: Dl645Version, parameter: &Dl645Parameter) -> DriverResult<ControlFootprint> {
    match parameter.function_code {
        Dl645FunctionCode::WriteData => {
            let di = parameter
                .di
                .ok_or_else(|| invalid("WriteData requires an explicit DI"))?;
            Di(di)
                .width(version.into())
                .map_err(|error| invalid(&error.to_string()))?;
            // The meter address is an engineering route, not a second physical identity.
            Ok(ControlFootprint::Object {
                space: "dlt645:di".into(),
                key: format!("{di:08x}"),
            })
        }
        Dl645FunctionCode::Freeze
        | Dl645FunctionCode::ClearMaxDemand
        | Dl645FunctionCode::ClearMeter
        | Dl645FunctionCode::ClearEvents => Ok(ControlFootprint::WholeAuthority),
        Dl645FunctionCode::BroadcastTimeSync => Err(invalid(
            "broadcast time synchronization affects multiple physical meters",
        )),
        Dl645FunctionCode::WriteAddress | Dl645FunctionCode::UpdateBaudRate => Err(invalid(
            "route-changing control requires an explicit engineering rebinding workflow",
        )),
        _ => Err(invalid(
            "control function has no complete implemented physical footprint",
        )),
    }
}

fn invalid(message: &str) -> DriverError {
    DriverError::ValidationError(format!("DL/T645 control: {message}"))
}

/// Ordered native request results; a fire-and-forget response is never acceptance.
#[derive(Default)]
pub(crate) struct WriteProgress {
    pub total: usize,
    pub attempted: usize,
    pub accepted: usize,
    pub unconfirmed: usize,
    pub rejection: Option<String>,
    pub not_sent: usize,
}

impl WriteProgress {
    /// Unconfirmed fire-and-forget requests may precede the first exception.
    pub(super) fn completion_bound(&self) -> Value {
        serde_json::json!({
            "protocol":"dlt645","acceptedRequests":self.total,"rejectedRequests":1,"exception":"0xff",
            "indeterminateRequests":self.total,"unconfirmedRequests":self.total,"provenUnsentRequests":self.total,
            "notAttemptedRequests":self.total,"ordering":"encoded-request-prefix"
        })
    }

    pub fn outcome(&self, reason: Option<String>) -> DriverResult<ControlOutcome> {
        let reason = reason.map(control::control_diagnostic);
        let rejected = usize::from(self.rejection.is_some());
        let uncertain = self.attempted.saturating_sub(self.accepted + rejected);
        let evidence = serde_json::json!({"protocol":"dlt645", "acceptedRequests":self.accepted,
            "rejectedRequests":rejected, "exception":self.rejection, "indeterminateRequests":uncertain,
            "unconfirmedRequests":self.unconfirmed, "provenUnsentRequests":self.not_sent, "notAttemptedRequests":self.total.saturating_sub(self.attempted),
            "ordering":"encoded-request-prefix"});
        if uncertain > 0 {
            Ok(ControlOutcome::Indeterminate {
                reason: reason
                    .unwrap_or_else(|| "DL/T645 has no complete correlated response".into()),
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
                reason: reason.unwrap_or_else(|| "Native writer transferred zero bytes".into()),
                evidence,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::BcdFormat;
    use ng_gateway_models::value::data_type::DataType;
    use ng_gateway_sdk::{control::ControlOutcome, transform::Transform};
    use ng_gateway_test_support::control_context::assert_batch_fits;

    fn parameter(function_code: Dl645FunctionCode, di: Option<u32>) -> Dl645Parameter {
        Dl645Parameter {
            name: "display".into(),
            key: "editable-key".into(),
            data_type: DataType::UInt32,
            required: true,
            default_value: None,
            max_value: None,
            min_value: None,
            transform: Transform::default(),
            bcd: Some(BcdFormat::new(4, 0, false, "1".into()).expect("valid test BCD field")),
            function_code,
            di,
        }
    }

    #[test]
    fn wire_di_not_editable_labels_defines_scope_and_whole_meter_overlaps() -> DriverResult<()> {
        let first = parameter(Dl645FunctionCode::WriteData, Some(0x9010));
        let mut alias = first.clone();
        alias.name = "renamed".into();
        alias.key = "another-key".into();
        let first = footprint(Dl645Version::V1997, &first)?;
        assert_eq!(first, footprint(Dl645Version::V1997, &alias)?);
        assert!(first.overlaps(&footprint(
            Dl645Version::V2007,
            &parameter(Dl645FunctionCode::ClearMeter, None)
        )?));
        assert!(footprint(
            Dl645Version::V1997,
            &parameter(Dl645FunctionCode::WriteData, Some(0x12349010))
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn bus_broadcast_and_route_mutation_are_not_single_meter_controls() {
        assert!(validate_address(Address::BROADCAST).is_err());
        assert!(validate_address(
            Address::try_from([0xaa; 6]).expect("valid wildcard address fixture")
        )
        .is_err());
        for function in [
            Dl645FunctionCode::BroadcastTimeSync,
            Dl645FunctionCode::WriteAddress,
            Dl645FunctionCode::UpdateBaudRate,
        ] {
            assert!(footprint(Dl645Version::V2007, &parameter(function, None)).is_err());
        }
    }

    #[test]
    fn unconfirmed_prefix_and_exception_fit_one_terminal_event() -> DriverResult<()> {
        let mut progress = WriteProgress {
            total: 101,
            attempted: 100,
            unconfirmed: 99,
            rejection: Some("0xff".into()),
            ..Default::default()
        };
        let bound = progress.completion_bound();
        let outcome = progress.outcome(None)?;
        assert_batch_fits(bound.clone(), &outcome);
        assert!(
            matches!(outcome, ControlOutcome::Indeterminate { evidence: Some(evidence), .. }
            if evidence["unconfirmedRequests"] == 99 && evidence["exception"] == "0xff")
        );
        progress.rejection = None;
        let lost = progress.outcome(Some("\0界\\".repeat(128)))?;
        assert_batch_fits(bound, &lost);
        Ok(())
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
