//! Immutable control resolution. Only the issuing adapter can interpret an opaque Method token.

use super::access::ControlObject;
use crate::{
    authentication::ControlRegistrationSession,
    domain::driver::DriverArtifactIdentity,
    error::{NGError, NGResult},
};
use ng_gateway_models::{
    control::{
        binding::{ControlBinding, ControlFootprint},
        method::MethodBinding,
    },
    identity::{ActionId, ChannelId, CredentialGeneration, DeviceId, PointId},
    value::{binary::BinaryValue, data_type::DataType, NGValue},
};
use ng_gateway_sdk::ingress::IngressGeneration;
use serde::{
    de::Error as _, ser::SerializeStruct, Deserialize, Deserializer, Serialize, Serializer,
};
use serde_json::{value::RawValue, Value};
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

/// The declared representation and its value cannot disagree in memory.
#[derive(Debug, Clone, PartialEq)]
pub struct Scalar(NGValue);

impl Scalar {
    /// One conversion may retain its input buffer. Two independently decoded
    /// values must still be charged separately, even when their contents match.
    fn pair_backing(&self, wire: &Self) -> Option<usize> {
        let logical = self.0.retained_heap_bytes()?;
        match (&self.0, &wire.0) {
            (NGValue::String(a), NGValue::String(b)) if Arc::ptr_eq(a, b) => Some(logical),
            (NGValue::Binary(a), NGValue::Binary(b)) if a.shares_backing(b) => {
                // Matching data pointers do not prove that external leases share an owner.
                let shared = BinaryValue::heap_bytes_for_len(a.len())?;
                logical.checked_add(b.retained_heap_bytes()?.checked_sub(shared)?)
            }
            _ => logical.checked_add(wire.0.retained_heap_bytes()?),
        }
    }
}

impl TryFrom<NGValue> for Scalar {
    type Error = NGError;

    fn try_from(value: NGValue) -> NGResult<Self> {
        if matches!(value, NGValue::Float32(n) if !n.is_finite())
            || matches!(value, NGValue::Float64(n) if !n.is_finite())
        {
            return Err(invalid());
        }
        Ok(Self(value))
    }
}

impl AsRef<NGValue> for Scalar {
    fn as_ref(&self) -> &NGValue {
        &self.0
    }
}

impl Serialize for Scalar {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut fields = serializer.serialize_struct("Scalar", 2)?;
        fields.serialize_field("dataType", &self.0.data_type())?;
        fields.serialize_field("value", &self.0)?;
        fields.end()
    }
}

impl<'de> Deserialize<'de> for Scalar {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Input {
            data_type: DataType,
            value: Value,
        }
        let Input { data_type, value } = Input::deserialize(decoder)?;
        if value.is_array() || value.is_object() {
            return Err(D::Error::custom("invalid control scalar"));
        }
        NGValue::try_from_json_scalar(data_type, &value)
            .map(Self)
            .ok_or_else(|| D::Error::custom("inconsistent control scalar"))
    }
}

/// Inputs are kept in the exact order of the protocol call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Parameter {
    /// Unique name from the projection.
    pub key: String,
    /// Original engineering value.
    pub logical: Scalar,
    /// Transformed driver input.
    pub wire: Scalar,
}

/// A typed scalar can serve as feedback. A complex Method argument is opaque to the gateway.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "encoding",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum MethodValue {
    /// Exact required primitive input.
    Scalar(Scalar),
    /// Explicit null, symbolic, structure or array token with its signature held by the target.
    Protocol(Arc<RawValue>),
}

impl PartialEq for MethodValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Scalar(a), Self::Scalar(b)) => a == b,
            (Self::Protocol(a), Self::Protocol(b)) => a.get() == b.get(),
            _ => false,
        }
    }
}

/// Omitted trailing inputs have no entry. Supplied null has its own protocol token.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MethodArgument {
    /// Original zero-based input position.
    pub position: u32,
    /// Declared input name.
    pub key: String,
    /// The corresponding scalar or original protocol token.
    pub value: MethodValue,
}

/// Exactly one control family, independent of the current runtime topology.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "input",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ResolvedControlTarget {
    /// Point write with independent logical and wire types.
    Point {
        point_id: PointId,
        point_key: String,
        point_name: String,
        logical: Scalar,
        wire: Scalar,
    },
    /// A parameterized driver command.
    ParameterAction {
        action_id: ActionId,
        action_name: String,
        command: String,
        parameters: Vec<Parameter>,
    },
    /// Method signature includes object, actual data types, ranks, dimensions and defaults.
    Method {
        action_id: ActionId,
        action_name: String,
        command: String,
        binding: Box<MethodBinding>,
        arguments: Vec<MethodArgument>,
    },
}

fn invalid() -> NGError {
    NGError::ConfigurationError("invalid resolved control identity or payload".into())
}

impl ResolvedControlTarget {
    /// Use the actual resolution for both the grant and the feedback subject.
    pub fn object(&self) -> ControlObject {
        match self {
            Self::Point { point_id, .. } => ControlObject::Point(*point_id),
            Self::ParameterAction { action_id, .. } | Self::Method { action_id, .. } => {
                ControlObject::Action(*action_id)
            }
        }
    }

    /// Return only a previously interpreted scalar from the immutable logical request.
    pub fn argument(&self, key: &str) -> Option<&NGValue> {
        match self {
            Self::Point { .. } => None,
            Self::ParameterAction { parameters, .. } => parameters
                .iter()
                .find(|item| item.key == key)
                .map(|item| item.logical.as_ref()),
            Self::Method { arguments, .. } => {
                let input = arguments.iter().find(|item| item.key == key)?;
                match &input.value {
                    MethodValue::Scalar(value) => Some(value.as_ref()),
                    MethodValue::Protocol(_) => None,
                }
            }
        }
    }

    fn validate(&self) -> NGResult<()> {
        let mut keys = BTreeSet::new();
        match self {
            Self::Point { point_key, .. } if !point_key.trim().is_empty() => Ok(()),
            Self::ParameterAction {
                parameters,
                command,
                ..
            } if !command.trim().is_empty()
                && parameters
                    .iter()
                    .all(|p| !p.key.is_empty() && keys.insert(&p.key)) =>
            {
                Ok(())
            }
            Self::Method {
                binding,
                arguments,
                command,
                ..
            } if !command.trim().is_empty() => {
                let signature = &binding.signature;
                if signature.object_id.is_empty()
                    || signature.method_id.is_empty()
                    || arguments.len() > signature.inputs.len()
                    || signature.inputs[arguments.len()..]
                        .iter()
                        .any(|v| !v.optional)
                {
                    return Err(invalid());
                }
                for (position, (arg, declared)) in
                    arguments.iter().zip(&signature.inputs).enumerate()
                {
                    if arg.position as usize != position
                        || arg.key != declared.name
                        || !keys.insert(&arg.key)
                    {
                        return Err(invalid());
                    }
                    let scalar_rank = matches!(declared.value_rank, -3..=-1);
                    match &arg.value {
                        MethodValue::Scalar(value)
                            if scalar_rank
                                && declared.data_type == Some(value.0.data_type())
                                && value.0.data_type() != DataType::Timestamp => {}
                        MethodValue::Protocol(raw) => {
                            let text = raw.get().trim();
                            let allowed = match declared.data_type {
                                None => text.starts_with(['{', '[']),
                                Some(DataType::Timestamp)
                                    if scalar_rank && text.starts_with('"') =>
                                {
                                    true
                                }
                                Some(DataType::String | DataType::Binary)
                                    if scalar_rank && text == "null" =>
                                {
                                    true
                                }
                                _ => {
                                    declared.value_rank != -1
                                        && (text.starts_with('[')
                                            || (declared.value_rank != -3 && text.starts_with('{')))
                                }
                            };
                            if !allowed {
                                return Err(invalid());
                            }
                        }
                        _ => return Err(invalid()),
                    }
                }
                Ok(())
            }
            _ => Err(invalid()),
        }
    }

    /// Count retained storage separately from the two serialized representations.
    pub fn backing(&self) -> Option<usize> {
        match self {
            Self::Point {
                point_key,
                point_name,
                logical,
                wire,
                ..
            } => point_key
                .capacity()
                .checked_add(point_name.capacity())?
                .checked_add(logical.pair_backing(wire)?),
            Self::ParameterAction {
                action_name,
                command,
                parameters,
                ..
            } => {
                let base = action_name
                    .capacity()
                    .checked_add(command.capacity())?
                    .checked_add(parameters.capacity().checked_mul(size_of::<Parameter>())?)?;
                parameters.iter().try_fold(base, |bytes, p| {
                    bytes
                        .checked_add(p.key.capacity())?
                        .checked_add(p.logical.pair_backing(&p.wire)?)
                })
            }
            Self::Method {
                action_name,
                command,
                binding,
                arguments,
                ..
            } => {
                let base = action_name
                    .capacity()
                    .checked_add(command.capacity())?
                    .checked_add(binding.retained_bytes())?
                    .checked_add(
                        arguments
                            .capacity()
                            .checked_mul(size_of::<MethodArgument>())?,
                    )?;
                arguments.iter().try_fold(base, |bytes, arg| {
                    bytes
                        .checked_add(arg.key.capacity())?
                        .checked_add(match &arg.value {
                            MethodValue::Scalar(v) => v.0.retained_heap_bytes()?,
                            MethodValue::Protocol(v) => {
                                v.get().len().checked_add(2 * size_of::<usize>())?
                            }
                        })
                })
            }
        }
    }
}

/// Host provenance of the original resolution. The physical fence may be wider than the request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Resolution {
    /// Permanent channel and device coordinates.
    pub channel_id: ChannelId,
    /// Actual resolved device.
    pub device_id: DeviceId,
    /// Human labels are never used to re-resolve a historical target.
    pub channel_name: String,
    /// Original device label.
    pub device_name: String,
    /// Loaded binary identity.
    pub driver_artifact: DriverArtifactIdentity,
    /// The exact configuration and physical connection used for resolution.
    pub association: IngressGeneration,
    /// Only present when mixed address spaces force a whole-authority exclusion.
    pub protocol_binding: Option<ControlBinding>,
    /// Command and typed logical evidence.
    pub target: ResolvedControlTarget,
}

impl Resolution {
    /// A broader exclusion must never change the issuing driver's actual coordinates.
    pub fn protocol<'a>(&'a self, exclusion: &'a ControlBinding) -> &'a ControlBinding {
        self.protocol_binding.as_ref().unwrap_or(exclusion)
    }

    /// Verify independent SQL columns and the authority projection before any interpretation.
    pub fn validate(
        &self,
        channel: ChannelId,
        device: DeviceId,
        exclusion: &ControlBinding,
    ) -> NGResult<()> {
        if channel != self.channel_id
            || device != self.device_id
            || self.driver_artifact.validate().is_err()
            || self.protocol_binding.as_ref().is_some_and(|binding| {
                !matches!(
                    exclusion.footprints.as_slice(),
                    [ControlFootprint::WholeAuthority]
                ) || !exclusion.covers(binding)
                    || !binding.footprints.is_sorted()
                    || binding.footprints.windows(2).any(|pair| pair[0] == pair[1])
            })
        {
            return Err(invalid());
        }
        self.target.validate()
    }

    /// Independently account the shared object in every receiving domain.
    pub fn backing(&self) -> Option<usize> {
        let artifact = &self.driver_artifact;
        let mut bytes =
            (size_of::<Self>() + 2 * size_of::<usize>()).checked_add(self.target.backing()?)?;
        for value in [
            &self.channel_name,
            &self.device_name,
            &artifact.driver_type,
            &artifact.checksum,
            &artifact.version,
            &artifact.boot_contract,
            &artifact.sdk_version,
        ] {
            bytes = bytes.checked_add(value.capacity())?;
        }
        if let Some(binding) = &self.protocol_binding {
            bytes = bytes.checked_add(
                binding
                    .footprints
                    .capacity()
                    .checked_mul(size_of::<ControlFootprint>())?,
            )?;
            for footprint in &binding.footprints {
                match footprint {
                    ControlFootprint::Object { space, key } => {
                        bytes = bytes
                            .checked_add(space.capacity())?
                            .checked_add(key.capacity())?
                    }
                    ControlFootprint::Range { space, .. } => {
                        bytes = bytes.checked_add(space.capacity())?
                    }
                    ControlFootprint::WholeAuthority => {}
                }
            }
        }
        Some(bytes)
    }
}

/// Historical proof is never used as a live authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UserAuthorization {
    /// Authenticated individual.
    pub user_id: i32,
    /// Original session, independent of current dispatch authority.
    pub session_id: Uuid,
    /// Credential revision when the transaction registered this operation.
    pub credential_generation: CredentialGeneration,
}

impl TryFrom<ControlRegistrationSession> for UserAuthorization {
    type Error = NGError;

    fn try_from(session: ControlRegistrationSession) -> NGResult<Self> {
        if session.user_id <= 0 || session.session_id.is_nil() {
            return Err(invalid());
        }
        Ok(Self {
            user_id: session.user_id,
            session_id: session.session_id,
            credential_generation: session.credential_generation.try_into()?,
        })
    }
}

/// Closed format. Older untyped records cannot be interpreted as this representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Format {
    /// The typed snapshot includes an explicit target family.
    #[serde(rename = "resolved-control.1")]
    Resolved,
}

/// Immutable registered evidence shared across current and history reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegisteredTarget {
    /// Storage contract discriminator.
    pub format: Format,
    /// Original runtime resolution, never re-resolved from a current model.
    pub resolution: Arc<Resolution>,
    /// Human registration proof, absent on app controls.
    pub user_authorization: Option<UserAuthorization>,
}
