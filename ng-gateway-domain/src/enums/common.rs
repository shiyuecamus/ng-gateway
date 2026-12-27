use crate::error::NGError;
use ng_gateway_models::artifact_platform::{BinaryArch, BinaryOsType};
use ng_gateway_sdk::southward::types::{
    AccessMode as TypesAccessMode, CollectionType as TypesCollectionType,
    DataPointType as TypesDataPointType, ReportType as TypesReportType, Status as TypesStatus,
};
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::{
    collections::HashMap,
    fmt::{Display, Error, Formatter},
    sync::LazyLock,
};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ToFromType {
    To,
    From,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum Status {
    Enabled = 0,
    Disabled = 1,
}

impl From<Status> for TypesStatus {
    fn from(value: Status) -> Self {
        match value {
            Status::Enabled => TypesStatus::Enabled,
            Status::Disabled => TypesStatus::Disabled,
        }
    }
}

impl From<TypesStatus> for Status {
    fn from(value: TypesStatus) -> Self {
        match value {
            TypesStatus::Enabled => Status::Enabled,
            TypesStatus::Disabled => Status::Disabled,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntityType {
    User,
    Role,
    Menu,
    Driver,
    Plugin,
    App,
    Channel,
    Device,
    Point,
    Action,
}

impl EntityType {
    /// Returns the string representation of the entity type
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::User => "USER",
            Self::Role => "ROLE",
            Self::Menu => "MENU",
            Self::Driver => "DRIVER",
            Self::Plugin => "NORTHWARD_PLUGIN",
            Self::App => "NORTHWARD_APP",
            Self::Channel => "CHANNEL",
            Self::Device => "DEVICE",
            Self::Point => "POINT",
            Self::Action => "ACTION",
        }
    }

    /// Returns the display name of the entity type
    pub fn name(&self) -> &'static str {
        match self {
            Self::User => "User",
            Self::Role => "Role",
            Self::Menu => "Menu",
            Self::Driver => "Driver",
            Self::Plugin => "NorthwardPlugin",
            Self::App => "NorthwardApp",
            Self::Channel => "Channel",
            Self::Device => "Device",
            Self::Point => "Point",
            Self::Action => "Action",
        }
    }

    /// Returns all operations supported by this entity type
    pub fn operations(&self) -> Vec<Operation> {
        RESOURCE_OPERATIONS.get(self).cloned().unwrap_or_default()
    }

    /// Returns all entity types
    pub fn all() -> Vec<EntityType> {
        vec![
            Self::User,
            Self::Role,
            Self::Menu,
            Self::Driver,
            Self::Plugin,
            Self::App,
            Self::Channel,
            Self::Device,
            Self::Point,
            Self::Action,
        ]
    }
}

impl Display for EntityType {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), Error> {
        write!(f, "{}", self.as_str())
    }
}

/// Operation enum representing different actions that can be performed on resources
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Operation {
    /// Create a resource
    Create,
    /// Read a resource
    Read,
    /// Write/Update a resource
    Write,
    /// Delete a resource
    Delete,
    /// Assign a resource
    Assign,
    /// Do action for a device
    DoAction,
    /// Read point from a device
    ReadPoint,
    /// Write point to a device
    WritePoint,
    /// Reset password
    ResetPassword,
}

impl Operation {
    /// Returns the string representation of the operation
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Create => "CREATE",
            Self::Read => "READ",
            Self::Write => "WRITE",
            Self::Delete => "DELETE",
            Self::Assign => "ASSIGN",
            Self::DoAction => "DO_ACTION",
            Self::ReadPoint => "READ_POINT",
            Self::WritePoint => "WRITE_POINT",
            Self::ResetPassword => "RESET_PASSWORD",
        }
    }
}

impl Display for Operation {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), Error> {
        write!(f, "{}", self.as_str())
    }
}

/// Global resource operations map defining which operations are allowed on each resource type
pub static RESOURCE_OPERATIONS: LazyLock<HashMap<EntityType, Vec<Operation>>> =
    LazyLock::new(|| {
        let mut map = HashMap::new();

        // User operations
        map.insert(
            EntityType::User,
            vec![
                Operation::Create,
                Operation::Read,
                Operation::Write,
                Operation::Delete,
                Operation::ResetPassword,
            ],
        );

        // Role operations
        map.insert(
            EntityType::Role,
            vec![
                Operation::Create,
                Operation::Read,
                Operation::Write,
                Operation::Delete,
                Operation::Assign,
            ],
        );

        // Northward plugin operations
        map.insert(
            EntityType::Plugin,
            vec![
                Operation::Create,
                Operation::Read,
                Operation::Write,
                Operation::Delete,
            ],
        );

        // Northward operations
        map.insert(
            EntityType::App,
            vec![
                Operation::Create,
                Operation::Read,
                Operation::Write,
                Operation::Delete,
            ],
        );

        // Channel operations
        map.insert(
            EntityType::Channel,
            vec![
                Operation::Create,
                Operation::Read,
                Operation::Write,
                Operation::Delete,
            ],
        );

        // Menu operations
        map.insert(
            EntityType::Menu,
            vec![
                Operation::Create,
                Operation::Read,
                Operation::Write,
                Operation::Delete,
                Operation::Assign,
            ],
        );

        // Point configuration and physical execution are separate permissions.
        map.insert(
            EntityType::Point,
            vec![
                Operation::WritePoint,
                Operation::Create,
                Operation::Read,
                Operation::Write,
                Operation::Delete,
            ],
        );

        // Action operations
        map.insert(
            EntityType::Action,
            vec![
                Operation::Create,
                Operation::Read,
                Operation::Write,
                Operation::Delete,
                Operation::DoAction,
            ],
        );

        // Device operations
        map.insert(
            EntityType::Device,
            vec![
                Operation::Create,
                Operation::Read,
                Operation::Write,
                Operation::Delete,
                Operation::DoAction,
                Operation::Assign,
                Operation::ReadPoint,
                Operation::WritePoint,
            ],
        );

        // Driver operations
        map.insert(
            EntityType::Driver,
            vec![
                Operation::Create,
                Operation::Read,
                Operation::Write,
                Operation::Delete,
            ],
        );

        map
    });

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum CollectionType {
    /// Device actively reports data to gateway
    Report = 0,
    /// Gateway actively collects data from device
    Collection = 1,
}

impl From<CollectionType> for TypesCollectionType {
    fn from(value: CollectionType) -> Self {
        match value {
            CollectionType::Report => TypesCollectionType::Report,
            CollectionType::Collection => TypesCollectionType::Collection,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum ReportType {
    /// Report data only when it changes
    Change = 0,
    /// Always report data
    Always = 1,
}

impl From<ReportType> for TypesReportType {
    fn from(value: ReportType) -> Self {
        match value {
            ReportType::Change => TypesReportType::Change,
            ReportType::Always => TypesReportType::Always,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum AccessMode {
    Read = 0,
    Write = 1,
    ReadWrite = 2,
}

impl TryFrom<i16> for AccessMode {
    type Error = NGError;

    fn try_from(value: i16) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(AccessMode::Read),
            1 => Ok(AccessMode::Write),
            2 => Ok(AccessMode::ReadWrite),
            _ => Err(NGError::Error(format!("Unsupported access mode: {value}"))),
        }
    }
}

impl From<AccessMode> for TypesAccessMode {
    fn from(value: AccessMode) -> Self {
        match value {
            AccessMode::Read => TypesAccessMode::Read,
            AccessMode::Write => TypesAccessMode::Write,
            AccessMode::ReadWrite => TypesAccessMode::ReadWrite,
        }
    }
}

impl From<TypesAccessMode> for AccessMode {
    fn from(value: TypesAccessMode) -> Self {
        match value {
            TypesAccessMode::Read => AccessMode::Read,
            TypesAccessMode::Write => AccessMode::Write,
            TypesAccessMode::ReadWrite => AccessMode::ReadWrite,
        }
    }
}
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum DataPointType {
    Attribute = 0,
    Telemetry = 1,
}

impl TryFrom<i16> for DataPointType {
    type Error = NGError;

    fn try_from(value: i16) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(DataPointType::Attribute),
            1 => Ok(DataPointType::Telemetry),
            _ => Err(NGError::Error(format!(
                "Unsupported data point type: {value}",
            ))),
        }
    }
}

impl From<DataPointType> for TypesDataPointType {
    fn from(value: DataPointType) -> Self {
        match value {
            DataPointType::Attribute => TypesDataPointType::Attribute,
            DataPointType::Telemetry => TypesDataPointType::Telemetry,
        }
    }
}

impl From<TypesDataPointType> for DataPointType {
    fn from(value: TypesDataPointType) -> Self {
        match value {
            TypesDataPointType::Attribute => DataPointType::Attribute,
            TypesDataPointType::Telemetry => DataPointType::Telemetry,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum SourceType {
    BuiltIn = 0,
    Custom = 1,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum OsType {
    Windows = 0,
    Linux = 1,
    Mac = 2,
    Unknown = 3,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum OsArch {
    X86_64 = 0,
    Arm64 = 1,
    Arm = 2,
    Unknown = 3,
}

impl From<BinaryArch> for OsArch {
    fn from(value: BinaryArch) -> Self {
        match value {
            BinaryArch::X86_64 => OsArch::X86_64,
            BinaryArch::Arm64 => OsArch::Arm64,
            BinaryArch::Arm => OsArch::Arm,
            BinaryArch::Unknown => OsArch::Unknown,
        }
    }
}

impl From<BinaryOsType> for OsType {
    fn from(value: BinaryOsType) -> Self {
        match value {
            BinaryOsType::Windows => OsType::Windows,
            BinaryOsType::Mac => OsType::Mac,
            BinaryOsType::Linux => OsType::Linux,
            BinaryOsType::Unknown => OsType::Unknown,
        }
    }
}
