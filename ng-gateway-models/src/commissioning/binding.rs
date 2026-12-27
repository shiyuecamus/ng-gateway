//! Typed, borrowed engineering coordinates. Native conversion remains responsible
//! for service semantics, firmware support and the device's actual representation.

use super::{opcua::Node, Protocol};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// The ordered engineering part of an installed channel. Connection fields
/// and member bindings have independent ownership and admission limits.
#[derive(Debug, Clone, Copy)]
pub enum Sources<'a> {
    /// MMS report control blocks.
    Reports(&'a [Value]),
    /// GOOSE subscribers.
    Goose(&'a [Value]),
}

impl<'a> Sources<'a> {
    /// Only the installed IEC 61850 driver owns these collection fields.
    pub fn from_channel(
        protocol: Protocol,
        config: &'a Value,
    ) -> Result<Option<Self>, InvalidBinding> {
        if protocol != Protocol::Iec61850 {
            return Ok(None);
        }
        let series = match config.get("protocol").and_then(Value::as_str) {
            Some("mms") => config
                .get("reportSources")
                .map(|v| v.as_array().map(|rows| Self::Reports(rows))),
            Some("goose") => config
                .get("sources")
                .map(|v| v.as_array().map(|rows| Self::Goose(rows))),
            _ => None,
        };
        match series {
            None => Ok(None),
            Some(Some(rows)) if rows.entries().len() <= 1024 => Ok(Some(rows)),
            _ => Err(InvalidBinding::Reference),
        }
    }

    /// Schema key used only on the original channel root.
    pub fn field(self) -> &'static str {
        match self {
            Self::Reports(_) => "reportSources",
            Self::Goose(_) => "sources",
        }
    }

    /// Borrow complete, ordered bindings, including repeated member selectors.
    pub fn entries(self) -> &'a [Value] {
        match self {
            Self::Reports(rows) | Self::Goose(rows) => rows,
        }
    }
}

/// Address failures cannot silently downgrade to another access mode.
#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum InvalidBinding {
    /// One incomplete or wrongly typed information object.
    #[error("IEC 104 requires an exact 24-bit IOA, TypeID and explicit command binding")]
    InformationObject,
    /// No verified local variable identifier.
    #[error("invalid stable OPC UA variable identity")]
    Variable,
    /// Only the source and its actual approved binding may identify an observed point.
    #[error("incomplete observation owner")]
    InstalledOwner,
    /// Missing or contradictory native purpose or selector.
    #[error("invalid IEC 61850 object reference, purpose or path")]
    Reference,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Exact identity assigned by the live installation to an observed attribute.
pub struct Installed {
    /// Original device, never a browser-provided business guess.
    pub device: i32,
    /// Point owning the original active observation.
    pub point: i32,
}

impl Installed {
    /// Both fields must be present or absent. Null and malformed values are not omission.
    pub fn read(config: &Value) -> Result<Option<Self>, InvalidBinding> {
        let id = |v: &Value| {
            v.as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or(InvalidBinding::InstalledOwner)
        };
        match (
            config.get("installedDeviceId"),
            config.get("installedPointId"),
        ) {
            (None, None) => Ok(None),
            (Some(device), Some(point)) => Ok(Some(Self {
                device: id(device)?,
                point: id(point)?,
            })),
            _ => Err(InvalidBinding::InstalledOwner),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
/// IEC 104 monitoring and command objects are different address spaces.
pub struct Information {
    ioa: u32,
    type_id: u8,
}

impl TryFrom<&Value> for Information {
    type Error = InvalidBinding;
    fn try_from(value: &Value) -> Result<Self, Self::Error> {
        let ioa = value
            .get("ioa")
            .and_then(Value::as_u64)
            .filter(|n| *n <= 0xff_ffff)
            .ok_or(InvalidBinding::InformationObject)?;
        let type_id = value
            .get("typeId")
            .and_then(Value::as_u64)
            .and_then(|n| u8::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or(InvalidBinding::InformationObject)?;
        Ok(Self {
            ioa: ioa as u32,
            type_id,
        })
    }
}

/// Exact process-command sequence used by both engineering and the driver.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ControlMode {
    /// Direct activation.
    #[default]
    Direct,
    /// A separate selection before the execute request.
    SelectBeforeOperate,
}

impl TryFrom<&Value> for ControlMode {
    type Error = InvalidBinding;
    fn try_from(value: &Value) -> Result<Self, Self::Error> {
        Self::deserialize(value).map_err(|_| InvalidBinding::InformationObject)
    }
}

impl Information {
    /// Checked IOA and exact unsigned TypeID.
    pub fn parts(self) -> (u32, u8) {
        (self.ioa, self.type_id)
    }
}

#[derive(Debug, Clone, Copy)]
/// Borrowed command, bound to one explicit control sequence.
pub struct Command<'a> {
    address: Information,
    mode: ControlMode,
    raw: &'a Value,
}

impl<'a> TryFrom<&'a Value> for Command<'a> {
    type Error = InvalidBinding;
    fn try_from(raw: &'a Value) -> Result<Self, Self::Error> {
        let address = Information::try_from(raw)?;
        let mode = ControlMode::try_from(
            raw.get("controlMode")
                .ok_or(InvalidBinding::InformationObject)?,
        )?;
        if !raw.as_object().is_some_and(|v| v.len() == 3) {
            return Err(InvalidBinding::InformationObject);
        }
        Ok(Self { address, mode, raw })
    }
}

impl<'a> Command<'a> {
    /// The approved address and dispatch profile are inseparable.
    pub fn parts(self) -> (Information, ControlMode) {
        (self.address, self.mode)
    }

    /// Original unmodified command declaration.
    pub fn original(self) -> &'a Value {
        self.raw
    }
}

#[derive(Debug, Clone, Copy)]
/// The signal identity is the monitor when present. A command-only point
/// can never accidentally match an existing monitor with the same IOA.
pub enum StationPoint<'a> {
    /// Monitor and optional separately declared command.
    Monitor {
        read: Information,
        command: Option<Command<'a>>,
    },
    /// Command without a monitoring address.
    Write(Command<'a>),
}

impl<'a> TryFrom<&'a Value> for StationPoint<'a> {
    type Error = InvalidBinding;
    fn try_from(raw: &'a Value) -> Result<Self, Self::Error> {
        let fields = raw.as_object().ok_or(InvalidBinding::InformationObject)?;
        if fields
            .keys()
            .any(|key| !matches!(key.as_str(), "ioa" | "typeId" | "write"))
        {
            return Err(InvalidBinding::InformationObject);
        }
        let command = raw.get("write").map(Command::try_from).transpose()?;
        if fields.contains_key("ioa") || fields.contains_key("typeId") {
            Ok(Self::Monitor {
                read: Information::try_from(raw)?,
                command,
            })
        } else {
            command
                .map(Self::Write)
                .ok_or(InvalidBinding::InformationObject)
        }
    }
}

impl StationPoint<'_> {
    /// Preserve the complete station discriminator, including an unassigned import.
    pub fn coordinate(self, station: &str) -> String {
        match self {
            Self::Monitor { read, .. } => format!("{station}:{}:{}", read.ioa, read.type_id),
            Self::Write(command) => format!(
                "{station}:command:{}:{}",
                command.address.ioa, command.address.type_id
            ),
        }
    }
}

/// Only the selector participates in the identity. Quality and time selectors
/// are retained in the raw projection and compared separately.
#[derive(Debug, Clone, Copy)]
pub struct Read<'a> {
    reference: &'a str,
    constraint: &'a str,
    path: &'a [Value],
    original: &'a Value,
}

fn text<'a>(value: &'a Value, name: &str) -> Result<&'a str, InvalidBinding> {
    value
        .get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !s.contains('\0'))
        .ok_or(InvalidBinding::Reference)
}

fn reference(value: &Value) -> Result<&str, InvalidBinding> {
    let name = text(value, "objectReference")?;
    if !name
        .split_once('/')
        .is_some_and(|(ld, member)| !ld.is_empty() && !member.is_empty() && !member.contains('/'))
    {
        return Err(InvalidBinding::Reference);
    }
    Ok(name)
}

fn path(value: &Value, maximum: usize) -> Result<&[Value], InvalidBinding> {
    let values = value.as_array().ok_or(InvalidBinding::Reference)?;
    if values.len() > maximum
        || values.iter().any(|v| {
            !v.as_str()
                .is_some_and(|s| !s.is_empty() && s.len() <= 255 && !s.contains('\0'))
                && !v.as_u64().is_some_and(|id| u32::try_from(id).is_ok())
        })
    {
        return Err(InvalidBinding::Reference);
    }
    Ok(values.as_slice())
}

impl<'a> TryFrom<&'a Value> for Read<'a> {
    type Error = InvalidBinding;
    fn try_from(original: &'a Value) -> Result<Self, Self::Error> {
        let path = match original.get("valuePath") {
            Some(value) => path(value, 32)?,
            None => &[],
        };
        Ok(Self {
            reference: reference(original)?,
            constraint: text(original, "functionalConstraint")?,
            path,
            original,
        })
    }
}

impl<'a> Read<'a> {
    /// Logical device validated with the original object reference.
    pub fn logical_device(self) -> &'a str {
        self.reference
            .split_once('/')
            .map_or(self.reference, |(ld, _)| ld)
    }

    /// Original read, including private quality/time selectors.
    pub fn original(self) -> &'a Value {
        self.original
    }
}

#[derive(Debug, Clone, Copy)]
/// Parameter writes require their own FCDA reference.
pub struct Parameter<'a> {
    reference: &'a str,
    constraint: &'a str,
    original: &'a Value,
}
impl<'a> TryFrom<&'a Value> for Parameter<'a> {
    type Error = InvalidBinding;
    fn try_from(original: &'a Value) -> Result<Self, Self::Error> {
        Ok(Self {
            reference: reference(original)?,
            constraint: text(original, "functionalConstraint")?,
            original,
        })
    }
}
impl<'a> Parameter<'a> {
    /// Preserve the exact writer declaration including its FC.
    pub fn original(self) -> &'a Value {
        self.original
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Purpose {
    Read,
    ReadWrite,
    ParameterWrite,
    Control,
    GooseRead,
}

#[derive(Debug, Clone, Copy)]
/// Exact native IEC purpose. GOOSE uses an ordered member and has no MMS writer.
pub enum Iec61850<'a> {
    /// Single read path.
    Read(Read<'a>),
    /// Independent read and parameter coordinates.
    ReadWrite {
        read: Read<'a>,
        write: Parameter<'a>,
    },
    /// Explicit write-only parameter.
    ParameterWrite(Parameter<'a>),
    /// Explicit IEC control object.
    Control { object: &'a str },
    /// Relative path below an ordered GOOSE member.
    GooseRead {
        source: &'a str,
        member: u16,
        path: &'a [Value],
    },
}

impl<'a> TryFrom<&'a Value> for Iec61850<'a> {
    type Error = InvalidBinding;
    fn try_from(value: &'a Value) -> Result<Self, Self::Error> {
        let missing = InvalidBinding::Reference;
        let purpose =
            Purpose::deserialize(value.get("kind").ok_or(missing)?).map_err(|_| missing)?;
        let body = value.get("configuration").ok_or(missing)?;
        Ok(match purpose {
            Purpose::Read => Self::Read(Read::try_from(body)?),
            Purpose::ReadWrite => Self::ReadWrite {
                read: Read::try_from(body.get("read").ok_or(missing)?)?,
                write: Parameter::try_from(body.get("write").ok_or(missing)?)?,
            },
            Purpose::ParameterWrite => Self::ParameterWrite(Parameter::try_from(body)?),
            Purpose::Control => Self::Control {
                object: reference(body)?,
            },
            Purpose::GooseRead => {
                let member = body.get("value").ok_or(missing)?;
                Self::GooseRead {
                    source: text(body, "sourceId")?,
                    member: member
                        .get("memberIndex")
                        .and_then(Value::as_u64)
                        .and_then(|n| u16::try_from(n).ok())
                        .ok_or(missing)?,
                    path: path(member.get("path").ok_or(missing)?, 64)?,
                }
            }
        })
    }
}

impl Iec61850<'_> {
    /// Selecting a local read path never silently authorizes another logical device.
    pub fn belongs_to(self, device: &str) -> bool {
        let same = |object: &str| object.split_once('/').is_some_and(|(ld, _)| ld == device);
        match self {
            Self::Read(read) => same(read.reference),
            Self::ReadWrite { read, write } => same(read.reference) && same(write.reference),
            Self::Control { object } => same(object),
            Self::ParameterWrite(write) => same(write.reference),
            Self::GooseRead { .. } => true,
        }
    }

    /// Produce the same ordered selector for publication, capture and inventory.
    pub fn coordinate(self) -> Result<String, InvalidBinding> {
        match self {
            Self::Read(read) | Self::ReadWrite { read, .. } => {
                serde_json::to_string(&(read.reference, read.constraint, read.path))
            }
            Self::GooseRead {
                source,
                member,
                path,
            } => serde_json::to_string(&("goose", source, member, path)),
            Self::Control { object } => serde_json::to_string(&("CO", object)),
            Self::ParameterWrite(write) => {
                serde_json::to_string(&("parameterWrite", write.reference, write.constraint))
            }
        }
        .map_err(|_| InvalidBinding::Reference)
    }
}

#[derive(Debug)]
/// Checked coordinate from one original native descriptor.
pub enum Native<'a> {
    /// Station monitoring or process command.
    Iec104(StationPoint<'a>),
    /// A local OPC UA Value attribute.
    OpcUa(Node<'a>),
    /// MMS or GOOSE projection.
    Iec61850(Iec61850<'a>),
}

impl<'a> TryFrom<(Protocol, &'a Value)> for Native<'a> {
    type Error = InvalidBinding;
    fn try_from((protocol, value): (Protocol, &'a Value)) -> Result<Self, Self::Error> {
        Ok(match protocol {
            Protocol::Iec104 => Self::Iec104(StationPoint::try_from(value)?),
            Protocol::OpcUa => {
                let node = value
                    .get("nodeId")
                    .and_then(Value::as_str)
                    .ok_or(InvalidBinding::Variable)?;
                Self::OpcUa(Node::try_from(node).map_err(|_| InvalidBinding::Variable)?)
            }
            Protocol::Iec61850 => Self::Iec61850(Iec61850::try_from(value)?),
        })
    }
}

impl Native<'_> {
    /// Scope IEC 104 by CA. OPC UA and IEC 61850 already contain their native scope.
    pub fn coordinate(&self, parent: &str) -> Result<String, InvalidBinding> {
        match self {
            Self::Iec104(signal) => Ok(signal.coordinate(parent)),
            Self::OpcUa(node) => Ok(node.to_string()),
            Self::Iec61850(signal) => signal.coordinate(),
        }
    }
}
