//! Typed ownership and access checks shared by comparison and publication.
//! Native private configuration is never mutated or treated as an authorization.

use super::candidate::{Intent, Selection};
use crate::enums::common::AccessMode;
use ng_gateway_models::{
    commissioning::{
        binding::{Command, Iec61850, Installed, Native, StationPoint},
        Entry, EntryKind, Protocol, ReviewReason,
    },
    control::method::{ActionTarget, Effect, Method, MethodBinding},
};
use ng_gateway_sdk::southward::commissioning::opcua_method_identity;
use serde::Deserialize;
use serde_json::{json, Value};

/// Scope captured at the time of acquisition, independently of the chosen business name.
pub struct Owner<'a> {
    /// Protocol of the draft and target.
    pub protocol: Protocol,
    /// Actual CA or logical device. UA uses the object's qualified address.
    pub parent: &'a str,
    /// The configured UA application identity.
    pub server: Option<&'a str>,
    /// A temporary discovery cannot be repurposed for a different server.
    pub isolated: bool,
}

/// A verified original and the only installed row it may name, if the
/// source was an observation of an already registered subscription.
pub struct Signal<'a> {
    entry: &'a Entry,
    native: Native<'a>,
    /// Passive alias constraint on UA and IEC 61850.
    pub installed: Option<Installed>,
}

/// Separate the address used as an index key from the borrowed declaration.
pub struct Located<'a> {
    /// Native address in the exact selected device.
    pub coordinate: String,
    /// Verified acquisition for this address.
    pub signal: Signal<'a>,
}

/// Independent write and read evidence must be checked before storage projection.
pub struct Binding {
    /// Effective access, preserving a site's prior selection when not overridden.
    pub access: AccessMode,
    /// Validated private projection, with the original acquisition stored separately.
    pub configuration: Value,
}

/// Only materialized installation or an explicit association determines the prior access.
pub struct Prior<'a> {
    /// Access carried by the original business object.
    pub access: AccessMode,
    /// Immutable native declaration from the opened version.
    pub configuration: &'a Value,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Variable<'a> {
    #[serde(borrow)]
    server_uri: Option<&'a str>,
    #[serde(borrow)]
    type_id: Option<&'a str>,
    value_rank: Option<i32>,
    dimensions: Option<Vec<u32>>,
    access_level: Option<u8>,
    user_access_level: Option<u8>,
}

impl Owner<'_> {
    /// Resolve exactly one address before consulting any business identifiers.
    pub fn signal<'a>(&self, entry: &'a Entry) -> Result<Located<'a>, ReviewReason> {
        if entry.purpose != EntryKind::Point || entry.unavailable.is_some() {
            return Err(ReviewReason::UnavailableOrNonPoint);
        }
        let config = &entry.configuration;
        let native = Native::try_from((self.protocol, config))
            .map_err(|_| ReviewReason::CoordinateMismatch)?;
        let same = entry.parent.is_empty() || entry.parent == self.parent;
        match &native {
            Native::Iec104(_) if !same => return Err(ReviewReason::DifferentStation),
            Native::Iec61850(point) if !same || !point.belongs_to(self.parent) => {
                return Err(ReviewReason::DifferentLogicalDevice)
            }
            Native::OpcUa(_) => {
                let info =
                    Variable::deserialize(config).map_err(|_| ReviewReason::CoordinateMismatch)?;
                if (self.isolated || info.server_uri.is_some())
                    && (info.server_uri.is_none() || info.server_uri != self.server)
                {
                    return Err(ReviewReason::ConfirmServerApplicationUri);
                }
                if self.isolated {
                    let granted = info
                        .access_level
                        .zip(info.user_access_level)
                        .map(|(a, b)| a & b)
                        .ok_or(ReviewReason::UnavailableOrNonPoint)?;
                    if info.value_rank != Some(-1)
                        || info.type_id.is_none()
                        || entry.readable != (granted & 1 != 0)
                        || entry.writable != (granted & 2 != 0)
                    {
                        return Err(ReviewReason::AccessChanged);
                    }
                }
            }
            Native::Iec104(_) | Native::Iec61850(_) => {}
        }
        let coordinate = native
            .coordinate(self.parent)
            .map_err(|_| ReviewReason::CoordinateMismatch)?;
        if coordinate != entry.native_id
            && !(self.protocol == Protocol::Iec104 && entry.parent.is_empty())
        {
            return Err(ReviewReason::CoordinateMismatch);
        }
        let installed = Installed::read(config)
            .map_err(|_| ReviewReason::ObservationIsBoundToTheInstalledTarget)?;
        if installed.is_some() != (entry.sample.is_some() && self.protocol != Protocol::Iec104) {
            return Err(ReviewReason::ObservationIsBoundToTheInstalledTarget);
        }
        Ok(Located {
            coordinate,
            signal: Signal {
                entry,
                native,
                installed,
            },
        })
    }
}

impl Signal<'_> {
    /// The original device and point must both match. A missing alias is never a new signal.
    pub fn check_alias(&self, device: Option<i32>, point: Option<i32>) -> Result<(), ReviewReason> {
        if self
            .installed
            .is_some_and(|id| Some(id.device) != device || Some(id.point) != point)
        {
            return Err(ReviewReason::ObservationIsBoundToTheInstalledTarget);
        }
        Ok(())
    }

    /// Published values are independent of whether a sample has been seen.
    /// An address change always produces a read-only proposal without copied grants.
    pub fn bind(
        &self,
        choice: &Selection,
        previous: Option<Prior<'_>>,
        engineering: bool,
    ) -> Result<Binding, ReviewReason> {
        let rebind = matches!(choice.intent, Intent::Associate { .. });
        let requested = choice.access.unwrap_or(AccessMode::Read);
        if rebind && requested != AccessMode::Read {
            return Err(ReviewReason::RebindRequiresANewSeparateControlConfirmation);
        }
        if requested == AccessMode::Read
            && (choice.write_binding.is_some()
                || !choice.applications.is_empty()
                || !choice.feedback.is_empty())
        {
            return Err(ReviewReason::UnverifiedControlBinding);
        }
        if requested != AccessMode::Write && !self.entry.readable {
            return Err(ReviewReason::UnsupportedReadAccess);
        }
        let explicit = choice.write_binding.as_ref();
        let original = &self.entry.configuration;
        let configuration = match &self.native {
            Native::Iec104(point) => station_configuration(*point, requested, explicit)?,
            Native::OpcUa(node) => {
                if explicit.is_some() || requested != AccessMode::Read && !self.entry.writable {
                    return Err(ReviewReason::UnsupportedWriteAccess);
                }
                // Only the Value node is a runtime binding. Discovery attributes are evidence.
                json!({"nodeId":node.to_string()})
            }
            Native::Iec61850(point) => {
                self.iec_configuration(*point, requested, explicit, original)?
            }
        };
        let mut effective = Binding {
            access: requested,
            configuration,
        };
        let Some(prior) = previous.filter(|_| !rebind) else {
            return Ok(effective);
        };
        if choice.access.is_none() {
            effective.access = prior.access;
            effective.configuration = match &self.native {
                Native::Iec61850(Iec61850::Read(read)) if engineering => {
                    match Iec61850::try_from(prior.configuration)
                        .map_err(|_| ReviewReason::NativeConfigurationChanged)?
                    {
                        Iec61850::ReadWrite { write, .. } => {
                            json!({"kind":"readWrite","configuration":{
                                "read":read.original(),"write":write.original()
                            }})
                        }
                        Iec61850::Read(_) => effective.configuration,
                        _ => return Err(ReviewReason::NativeConfigurationChanged),
                    }
                }
                Native::Iec61850(_)
                    if !engineering
                        && self.entry.sample.is_none()
                        && prior.configuration != original =>
                {
                    return Err(ReviewReason::NativeConfigurationChanged);
                }
                _ => prior.configuration.clone(),
            };
        } else if self.entry.sample.is_some() && self.installed.is_some() {
            // An installed observation does not supply a write address. Never
            // leak observation-only fields into the driver's configuration.
            if requested != AccessMode::Read {
                return Err(ReviewReason::UnsupportedWriteAccess);
            }
            effective.configuration = match &self.native {
                Native::Iec61850(Iec61850::Read(read) | Iec61850::ReadWrite { read, .. }) => {
                    json!({"kind":"read","configuration":read.original()})
                }
                Native::Iec61850(Iec61850::GooseRead { .. }) => prior.configuration.clone(),
                Native::OpcUa(_) => prior.configuration.clone(),
                _ => return Err(ReviewReason::UnsupportedReadAccess),
            };
        }
        Ok(effective)
    }

    fn iec_configuration(
        &self,
        signal: Iec61850<'_>,
        access: AccessMode,
        write: Option<&Value>,
        raw: &Value,
    ) -> Result<Value, ReviewReason> {
        match (access, signal, write) {
            (AccessMode::Read, Iec61850::Read(_) | Iec61850::GooseRead { .. }, None) => {
                Ok(raw.clone())
            }
            (AccessMode::Read, Iec61850::ReadWrite { read, .. }, None) => {
                Ok(json!({"kind":"read","configuration":read.original()}))
            }
            (AccessMode::ReadWrite, Iec61850::Read(read), Some(binding))
                if self.entry.sample.is_none() =>
            {
                let proposed = Iec61850::try_from(binding)
                    .map_err(|_| ReviewReason::ExplicitControlBindingRequired)?;
                let Iec61850::ParameterWrite(parameter) = proposed else {
                    return Err(ReviewReason::ExplicitControlBindingRequired);
                };
                let device = read.logical_device();
                if !proposed.belongs_to(device) {
                    return Err(ReviewReason::DifferentLogicalDevice);
                }
                Ok(
                    json!({"kind":"readWrite","configuration":{"read":read.original(),"write":parameter.original()}}),
                )
            }
            (AccessMode::ReadWrite, Iec61850::ReadWrite { .. }, None)
            | (AccessMode::Write, Iec61850::ParameterWrite(_) | Iec61850::Control { .. }, None)
                if self.entry.writable =>
            {
                Ok(raw.clone())
            }
            _ => Err(ReviewReason::ExplicitControlBindingRequired),
        }
    }
}

/// Validate the two IEC 104 coordinates without cloning or editing the raw map.
fn station_configuration(
    signal: StationPoint<'_>,
    access: AccessMode,
    explicit: Option<&Value>,
) -> Result<Value, ReviewReason> {
    let declared = match signal {
        StationPoint::Monitor { command, .. } => command,
        StationPoint::Write(command) => Some(command),
    };
    let command = || {
        let original = declared.map(Command::original);
        let requested = explicit
            .or(original)
            .ok_or(ReviewReason::ExplicitCommandRequired)?;
        if original.is_some_and(|v| v != requested) {
            return Err(ReviewReason::DifferentCommandAddress);
        }
        Command::try_from(requested).map_err(|_| ReviewReason::ExplicitCommandRequired)?;
        Ok(requested)
    };
    match (signal, access) {
        (StationPoint::Monitor { read, .. }, AccessMode::Read) => {
            serde_json::to_value(read).map_err(|_| ReviewReason::CoordinateMismatch)
        }
        (StationPoint::Monitor { read, .. }, AccessMode::ReadWrite) => {
            #[derive(serde::Serialize)]
            struct Pair<'a> {
                #[serde(flatten)]
                read: ng_gateway_models::commissioning::binding::Information,
                write: &'a Value,
            }
            serde_json::to_value(Pair {
                read,
                write: command()?,
            })
            .map_err(|_| ReviewReason::CoordinateMismatch)
        }
        (StationPoint::Write(_), AccessMode::Write) => Ok(json!({"write":command()?})),
        (StationPoint::Monitor { .. }, AccessMode::Write) => {
            Err(ReviewReason::WriteOnlyRequiresACommandSource)
        }
        (StationPoint::Write(_), _) => Err(ReviewReason::UnsupportedReadAccess),
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
enum Discovered {
    #[serde(rename = "opcua_method")]
    Method {
        signature: Method,
        #[serde(rename = "userExecutable")]
        permitted: bool,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IntentBinding {
    effect: Effect,
    output_limit: u32,
}

enum Contract {
    Session(Method),
    Declaration(Box<MethodBinding>),
}

/// A native Method belongs to the owning Object, not to its display name.
pub struct MethodOffer(Contract);

impl MethodOffer {
    /// Retain exact ordered arguments, including types, defaults and declaration.
    pub fn signature(&self) -> &Method {
        match &self.0 {
            Contract::Session(signature) => signature,
            Contract::Declaration(binding) => &binding.signature,
        }
    }

    /// The engineer declares effects. Changing a declaration requires a new original.
    pub fn bind(self, selection: &Selection) -> Result<ActionTarget, ReviewReason> {
        if selection.intent != Intent::Add
            || selection.access != Some(AccessMode::Write)
            || selection.data_type.is_some()
            || selection.unit.is_some()
            || selection.offset.is_some()
            || selection.scale.is_some()
            || selection.negate.is_some()
            || selection.reconciled.is_some()
        {
            return Err(ReviewReason::InvalidMethodSelection);
        }
        let input = selection
            .write_binding
            .as_ref()
            .ok_or(ReviewReason::DeclareMethodEffect)?;
        let intent =
            IntentBinding::deserialize(input).map_err(|_| ReviewReason::DeclareMethodEffect)?;
        if !(64..=65536).contains(&intent.output_limit) {
            return Err(ReviewReason::DeclareMethodEffect);
        }
        let binding = match self.0 {
            Contract::Session(signature) => Box::new(MethodBinding {
                signature,
                effect: intent.effect,
                output_limit: intent.output_limit,
            }),
            Contract::Declaration(binding) => {
                if binding.effect != intent.effect || binding.output_limit != intent.output_limit {
                    return Err(ReviewReason::DeclaredMethodBindingChanged);
                }
                binding
            }
        };
        Ok(ActionTarget::OpcuaMethod(binding))
    }
}

impl Owner<'_> {
    /// A denied executable attribute cannot be overridden by an uploaded permission.
    pub fn method(&self, entry: &Entry) -> Result<MethodOffer, ReviewReason> {
        if self.protocol != Protocol::OpcUa
            || entry.purpose != EntryKind::Action
            || entry.unavailable.is_some()
            || !entry.writable
        {
            return Err(ReviewReason::InvalidMethodSelection);
        }
        let contract = if self.isolated {
            let Discovered::Method {
                signature,
                permitted,
            } = Discovered::deserialize(&entry.configuration)
                .map_err(|_| ReviewReason::InvalidMethodSelection)?;
            if !permitted {
                return Err(ReviewReason::InvalidMethodSelection);
            }
            Contract::Session(signature)
        } else {
            let ActionTarget::OpcuaMethod(binding) =
                ActionTarget::deserialize(&entry.configuration)
                    .map_err(|_| ReviewReason::InvalidMethodSelection)?
            else {
                return Err(ReviewReason::InvalidMethodSelection);
            };
            Contract::Declaration(binding)
        };
        let offer = MethodOffer(contract);
        let signature = offer.signature();
        if Some(signature.server_uri.as_str()) != self.server {
            return Err(ReviewReason::ConfirmServerApplicationUri);
        }
        if signature.object_id != entry.parent
            || entry.native_id
                != opcua_method_identity(
                    &signature.server_uri,
                    &signature.object_id,
                    &signature.method_id,
                )
        {
            return Err(ReviewReason::WrongMethodOwner);
        }
        Ok(offer)
    }
}

/// Compare only the native facts that affect identity and execution. The
/// generation of a captured sample is never mistaken for a new point identity.
pub fn same_declaration(
    protocol: Protocol,
    prior: &Entry,
    offered: &Entry,
) -> Result<bool, ReviewReason> {
    if prior.unit != offered.unit
        || prior.data_type != offered.data_type
        || prior.readable != offered.readable
        || prior.writable != offered.writable
    {
        return Ok(false);
    }
    let before = &prior.configuration;
    let after = &offered.configuration;
    match protocol {
        Protocol::Iec104 => Ok(before == after),
        Protocol::OpcUa => {
            let a = Variable::deserialize(before).map_err(|_| ReviewReason::CoordinateMismatch)?;
            let b = Variable::deserialize(after).map_err(|_| ReviewReason::CoordinateMismatch)?;
            Ok(a == b)
        }
        Protocol::Iec61850 => Ok(before.get("configuration") == after.get("configuration")
            && before.get("kind") == after.get("kind")),
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/domain/commissioning/binding.rs"]
mod tests;
