//! Registered read-only interrogation and one canonical native request conversion.

use crate::handle::Iec104Handle;
use bytes::Bytes;
use ng_gateway_models::artifact_platform::BinaryOsType;
use ng_gateway_sdk::{
    capability::{Context, Definition, Reply, ResourcePermission},
    error::{DriverError, DriverResult},
};
use ng_proto_iec104::{
    asdu::{Address, Asdu, Cause, Identifier, Transmission, TypeId, VariableStructure},
    command::{CounterQualifier, Freeze, InterrogationQualifier, Message, Object, Request, Value},
    interrogation::{Conclusion, Kind, Target as NativeTarget, Transaction},
};
use serde::Deserialize;
use serde_json::json;

pub(crate) const INTERROGATE: &str = "ng:southward:iec104:interrogation:boot";

pub(crate) const DEFINITIONS: &[Definition] = &[Definition {
    id: INTERROGATE,
    permission_scope: "channel:read",
    resource_permission: Some(ResourcePermission {
        resource: "CHANNEL",
        operation: "READ",
    }),
    platforms: &[
        BinaryOsType::Linux,
        BinaryOsType::Mac,
        BinaryOsType::Windows,
    ],
    request_schema: r#"{"oneOf":[{"type":"object","additionalProperties":false,"required":["kind","ca","qualifier"],"properties":{"kind":{"const":"general"},"ca":{"type":"integer","minimum":1,"maximum":65534},"qualifier":{"type":"integer","minimum":20,"maximum":36}}},{"type":"object","additionalProperties":false,"required":["kind","ca","qualifier"],"properties":{"kind":{"const":"counter"},"ca":{"type":"integer","minimum":1,"maximum":65534},"qualifier":{"type":"integer","minimum":1,"maximum":5}}}]}"#,
    response_schema: r#"{"type":"object","additionalProperties":false,"required":["config_epoch","session_epoch","request","result","local_write","acceptance","termination","association_dropped_asdus"],"properties":{"config_epoch":{"type":"string","pattern":"^[0-9]+$"},"session_epoch":{"type":"string","pattern":"^[0-9]+$"},"request":{"type":"object","additionalProperties":false,"required":["kind","ca","qualifier"],"properties":{"kind":{"enum":["general","counter"]},"ca":{"type":"integer","minimum":1,"maximum":65534},"qualifier":{"type":"integer","minimum":1,"maximum":36}}},"result":{"enum":["completed","rejected"]},"local_write":{"type":"object","additionalProperties":false,"required":["send_sequence","transmission_ordinal","wire_bytes"],"properties":{"send_sequence":{"type":"integer","minimum":0,"maximum":32767},"transmission_ordinal":{"type":"string","pattern":"^[0-9]+$"},"wire_bytes":{"type":"integer","minimum":1,"maximum":255}}},"acceptance":{"oneOf":[{"type":"null"},{"type":"array","items":{"type":"integer","minimum":0,"maximum":32767},"minItems":3,"maxItems":3}]},"termination":{"type":"array","items":{"type":"integer","minimum":0,"maximum":32767},"minItems":3,"maxItems":3},"association_dropped_asdus":{"type":"string","pattern":"^[0-9]+$"}}}"#,
    max_request_bytes: 512,
    max_response_bytes: 2048,
    timeout_ms: 15_000,
    requires_ready: true,
}];

/// Target selection is shared by configured acquisition and the operator capability.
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
enum Input {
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

impl Iec104Handle {
    /// Observe one configured source without granting a protocol write or control stage.
    pub(crate) async fn query(
        &self,
        id: &str,
        payload: Bytes,
        context: Context,
    ) -> DriverResult<Reply> {
        if id != INTERROGATE {
            return Err(DriverError::CapabilityNotSupported {
                capability_id: id.into(),
            });
        }
        context.check()?;
        if payload.len() > DEFINITIONS[0].max_request_bytes {
            return Err(DriverError::ConfigurationError(
                "Interrogation request exceeds its registered byte limit".into(),
            ));
        }
        let input: Input = serde_json::from_slice(&payload)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        let target = Target::try_from(input)?;
        let key = NativeTarget::from(target);
        self.validate_interrogation_source(key.common_address)?;
        let live = self.live_session().await?;
        let reply = live
            .protocol
            .interrogate(
                Asdu::try_from(target)?,
                context.deadline(),
                context.cancellation().clone(),
            )
            .await
            .map_err(DriverError::from)?;
        context.respond(&json!({
            "config_epoch":live.generation.config_epoch.to_string(),
            "session_epoch":live.generation.session_epoch.to_string(),
            "request":{"kind":match key.kind {Kind::General=>"general",Kind::Counter=>"counter"},"ca":key.common_address,"qualifier":reply.qualifier},
            "result":match reply.result {Conclusion::Completed=>"completed",Conclusion::Rejected(_)=>"rejected"},
            "local_write":{"send_sequence":reply.written.send_sequence,"transmission_ordinal":reply.transmission_ordinal.to_string(),"wire_bytes":reply.written.wire_bytes},
            "acceptance":reply.acceptance,"termination":reply.terminal,
            "association_dropped_asdus":live.protocol.dropped_asdus().to_string(),
        })).map_err(DriverError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
