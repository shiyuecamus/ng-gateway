//! Physical IEC104 exclusion claims derived from the exact prepared command bytes.

use ng_proto_iec104::{
    asdu::TypeId,
    command::{Message, Request},
    confirmation::Operation,
};

use ng_gateway_sdk::{
    control_binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    error::{DriverError, DriverResult},
};
use ng_proto_iec104::asdu::Asdu;

/// CA and the actual three-octet IOA share one coordinate space regardless of
/// command type, point key or action identity. Unsupported system commands never
/// fall back to a whole-device claim.
pub(crate) fn binding_for_commands(
    authority_id: PhysicalAuthorityId,
    commands: &[Asdu],
) -> DriverResult<ControlBinding> {
    if commands.is_empty() {
        return Err(DriverError::ValidationError(
            "IEC104 control has no commands".into(),
        ));
    }
    let mut footprints = Vec::with_capacity(commands.len());
    let mut selects = false;
    for command in commands {
        if !matches!(
            command.identifier.type_id,
            TypeId::C_SC_NA_1
                | TypeId::C_SC_TA_1
                | TypeId::C_DC_NA_1
                | TypeId::C_DC_TA_1
                | TypeId::C_RC_NA_1
                | TypeId::C_RC_TA_1
                | TypeId::C_SE_NA_1
                | TypeId::C_SE_TA_1
                | TypeId::C_SE_NB_1
                | TypeId::C_SE_TB_1
                | TypeId::C_SE_NC_1
                | TypeId::C_SE_TC_1
                | TypeId::C_BO_NA_1
                | TypeId::C_BO_TA_1
        ) {
            return Err(DriverError::ValidationError("IEC104 interrogation or unsupported system command has no declared control footprint".into()));
        }
        let facts = Message::try_from((command.identifier, command.raw.as_ref()))
            .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        let request = Request::try_from(facts)
            .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        let operation = Operation::try_from(request)
            .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        selects |= operation == Operation::Select;
        if operation == Operation::Cancel {
            return Err(DriverError::ValidationError(
                "IEC104 control intent must begin with Select or Execute, never Cancel".into(),
            ));
        }
        ng_proto_iec104::confirmation::Transaction::try_from(request)
            .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        let ca = command.identifier.common_address;
        if ca == 0 || ca == u16::MAX {
            return Err(DriverError::ValidationError(
                "IEC104 individual control requires a nonzero, non-broadcast common address".into(),
            ));
        }
        let ioa = u32::from(facts.object().address);
        let key = serde_json::to_string(&(ca, ioa))
            .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        footprints.push(ControlFootprint::Object {
            space: "iec104.ca-ioa".into(),
            key,
        });
    }
    footprints.sort_unstable();
    footprints.dedup();
    if selects && footprints.len() != commands.len() {
        return Err(DriverError::ValidationError(
            "IEC104 SBO batch contains an aliased physical target".into(),
        ));
    }
    Ok(ControlBinding {
        authority_id,
        footprints,
        requires_termination: true,
        requires_release: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_proto_iec104::{
        asdu::{Address, Cause, Identifier, Transmission, VariableStructure},
        command::{Double, Object, OutputMode, Single, SwitchState, Value},
    };
    use std::str::FromStr;

    /// An exact single-object request passes through the actual native-to-runtime adapter.
    fn request(
        type_id: TypeId,
        cause: Transmission,
        ca: u16,
        address: Address,
        value: Value,
    ) -> anyhow::Result<Asdu> {
        let message = Message::try_from((
            Identifier {
                type_id,
                variable: VariableStructure::try_from((false, 1))?,
                transmission: cause,
                originator: 0,
                common_address: ca,
            },
            Object {
                address,
                value,
                time: None,
            },
        ))?;
        Ok(Asdu::try_from(Request::try_from(message)?)?)
    }

    /// COI cause and local-parameter-change facts cannot trade bit positions.
    #[test]
    fn initialization_facts_keep_the_original_cause_and_parameter_change_bit() -> anyhow::Result<()>
    {
        let asdu = Asdu::try_from(bytes::Bytes::from_static(&[
            70, 1, 4, 0, 1, 0, 0, 0, 0, 0x82,
        ]))?;
        let facts = Message::try_from((asdu.identifier, asdu.raw.as_ref()))?;
        let Value::Initialization(cause) = facts.object().value else {
            anyhow::bail!("COI absent");
        };
        assert_eq!(cause.cause(), 2);
        assert!(cause.parameters_changed());
        Ok(())
    }

    /// A received confirmation is not an outgoing read request.
    #[test]
    fn system_request_causes_cannot_be_silently_rewritten() -> anyhow::Result<()> {
        let cause = Transmission {
            test: false,
            negative: false,
            cause: Cause::ActivationCon,
        };
        assert!(request(
            TypeId::C_RD_NA_1,
            cause,
            1,
            Address::from([7, 0, 0]),
            Value::Read
        )
        .is_err());
        Ok(())
    }

    /// Raw reserved states remain facts but cannot become another outgoing operation.
    #[test]
    fn invalid_control_state_is_not_reduced_modulo_four() -> anyhow::Result<()> {
        let cause = Transmission {
            test: false,
            negative: false,
            cause: Cause::Activation,
        };
        assert!(request(
            TypeId::C_DC_NA_1,
            cause,
            1,
            Address::from([7, 0, 0]),
            Value::Double(Double::from(4))
        )
        .is_err());
        assert!(SwitchState::try_from(4).is_err());
        Ok(())
    }

    #[test]
    fn command_variants_and_aliases_lock_the_same_physical_object(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let authority = PhysicalAuthorityId::from_str("00000000-0000-0000-0000-000000000001")?;
        let cause = Transmission {
            test: false,
            negative: false,
            cause: Cause::Activation,
        };
        let single = request(
            TypeId::C_SC_NA_1,
            cause,
            4,
            Address::from([255, 255, 0]),
            Value::Single(Single::new(true, false, OutputMode::DeviceDefault)),
        )?;
        let double = request(
            TypeId::C_DC_NA_1,
            cause,
            4,
            Address::from([255, 255, 0]),
            Value::Double(Double::new(
                SwitchState::Off,
                false,
                OutputMode::DeviceDefault,
            )),
        )?;
        let first = binding_for_commands(authority, std::slice::from_ref(&single))?;
        assert_eq!(first, binding_for_commands(authority, &[double])?);
        assert_eq!(
            first.footprints,
            vec![ControlFootprint::Object {
                space: "iec104.ca-ioa".into(),
                key: "[4,65535]".into()
            }]
        );
        let other = request(
            TypeId::C_SC_NA_1,
            cause,
            5,
            Address::from([255, 255, 0]),
            Value::Single(Single::new(true, false, OutputMode::DeviceDefault)),
        )?;
        assert_ne!(first, binding_for_commands(authority, &[other])?);
        let high = request(
            TypeId::C_SC_NA_1,
            cause,
            4,
            Address::from([255, 255, 1]),
            Value::Single(Single::new(true, false, OutputMode::DeviceDefault)),
        )?;
        assert_eq!(&high.raw[..3], &[255, 255, 1]);
        assert_ne!(first, binding_for_commands(authority, &[high])?);
        let diagnostic = request(
            TypeId::C_IC_NA_1,
            cause,
            4,
            Address::default(),
            Value::Interrogation(20),
        )?;
        assert!(matches!(
            binding_for_commands(authority, &[diagnostic]),
            Err(DriverError::ValidationError(_))
        ));
        for cause in [Cause::Activation, Cause::Deactivation] {
            let mut selection = single.clone();
            selection.raw = bytes::Bytes::from(vec![255, 255, 0, 0x81]);
            selection.identifier.transmission.cause = cause;
            let result = binding_for_commands(authority, &[selection]);
            if cause == Cause::Activation {
                assert_eq!(result?, first);
            } else {
                assert!(matches!(result, Err(DriverError::ValidationError(_))));
            }
        }
        let mut missing = single.clone();
        missing.raw = bytes::Bytes::from_static(&[0, 0]);
        assert!(matches!(
            binding_for_commands(authority, &[missing]),
            Err(DriverError::ValidationError(_))
        ));
        let mut broadcast = single;
        broadcast.identifier.common_address = u16::MAX;
        assert!(matches!(
            binding_for_commands(authority, &[broadcast]),
            Err(DriverError::ValidationError(_))
        ));
        Ok(())
    }
}
