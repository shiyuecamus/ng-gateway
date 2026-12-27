//! One canonical request conversion for scheduled acquisition and explicit isolated queries.

use ng_gateway_sdk::error::{DriverError, DriverResult};
use ng_proto_iec104::{
    asdu::{Address, Asdu, Cause, Identifier, Transmission, TypeId, VariableStructure},
    command::{CounterQualifier, Freeze, InterrogationQualifier, Message, Object, Request, Value},
    interrogation::{Kind, Target as NativeTarget, Transaction},
};
use serde::Deserialize;
/// Target selection is shared by configured acquisition and isolated commissioning.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Target {
    General {
        ca: u16,
        qoi: InterrogationQualifier,
    },
    Counter {
        ca: u16,
        qcc: CounterQualifier,
    },
}

impl From<Target> for NativeTarget {
    fn from(target: Target) -> Self {
        let (common_address, kind) = match target {
            Target::General { ca, .. } => (ca, Kind::General),
            Target::Counter { ca, .. } => (ca, Kind::Counter),
        };
        Self {
            common_address,
            kind,
        }
    }
}

impl TryFrom<Target> for Asdu {
    type Error = DriverError;

    fn try_from(target: Target) -> DriverResult<Self> {
        let (common_address, type_id, value) = match target {
            Target::General { ca, qoi } => {
                (ca, TypeId::C_IC_NA_1, Value::Interrogation(u8::from(qoi)))
            }
            Target::Counter { ca, qcc } => (
                ca,
                TypeId::C_CI_NA_1,
                Value::CounterInterrogation(u8::from(qcc)),
            ),
        };
        let message = Message::try_from((
            Identifier {
                type_id,
                variable: VariableStructure::try_from((false, 1))
                    .map_err(|error| DriverError::ConfigurationError(error.to_string()))?,
                transmission: Transmission {
                    cause: Cause::Activation,
                    test: false,
                    negative: false,
                },
                originator: 0,
                common_address,
            },
            Object {
                address: Address::default(),
                value,
                time: None,
            },
        ))
        .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        let request = Request::try_from(message)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        Transaction::try_from(request)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        Asdu::try_from(request).map_err(|error| DriverError::ConfigurationError(error.to_string()))
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum Input {
    General { ca: u16, qualifier: u8 },
    Counter { ca: u16, qualifier: u8 },
}

impl TryFrom<Input> for Target {
    type Error = DriverError;

    fn try_from(input: Input) -> DriverResult<Self> {
        let target = match input {
            Input::General { ca, qualifier } => Self::General {
                ca,
                qoi: InterrogationQualifier::try_from(qualifier)
                    .map_err(|error| DriverError::ConfigurationError(error.to_string()))?,
            },
            Input::Counter { ca, qualifier } => {
                let qcc = CounterQualifier::try_from(qualifier)
                    .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
                if qcc.freeze() != Freeze::Read {
                    return Err(DriverError::ConfigurationError(
                        "Counter interrogation capability does not permit freeze or reset".into(),
                    ));
                }
                Self::Counter { ca, qcc }
            }
        };
        Asdu::try_from(target)?;
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::error::Error as StdError;

    /// Observational authority cannot carry a hidden write, an arbitrary station,
    /// an obsolete field or a raw counter freeze/reset qualifier.
    #[test]
    fn wire_request_admission_cannot_smuggle_side_effects_or_broadcasts(
    ) -> Result<(), Box<dyn StdError>> {
        for input in [
            json!({"kind":"counter","ca":1,"qualifier":69}),
            json!({"kind":"counter","ca":1,"qualifier":133}),
            json!({"kind":"counter","ca":1,"qualifier":197}),
            json!({"kind":"general","ca":0,"qualifier":20}),
            json!({"kind":"general","ca":65535,"qualifier":20}),
            json!({"kind":"general","ca":1,"qualifier":20,"freeze":true}),
            json!({"kind":"general","ca":1,"qualifier":20,"startupQoi":20}),
        ] {
            let admitted = serde_json::from_value::<Input>(input)
                .is_ok_and(|input| Target::try_from(input).is_ok());
            assert!(!admitted);
        }
        for (kind, qualifier, expected_type) in [
            ("general", 20, TypeId::C_IC_NA_1),
            ("counter", 5, TypeId::C_CI_NA_1),
        ] {
            let target = Target::try_from(serde_json::from_value::<Input>(
                json!({"kind":kind,"ca":0x1234,"qualifier":qualifier}),
            )?)?;
            let asdu = Asdu::try_from(target)?;
            assert_eq!(asdu.identifier.type_id, expected_type);
            assert_eq!(asdu.raw.as_ref(), &[0, 0, 0, qualifier]);
            assert_eq!(asdu.identifier.common_address, 0x1234);
        }
        Ok(())
    }
}
