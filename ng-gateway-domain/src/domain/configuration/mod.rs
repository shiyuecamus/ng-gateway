//! Persisted desired and applied channel configuration, independent of link health.

pub mod edit;
mod footprint;

use crate::{
    domain::{
        action::{NewAction, UpdateAction},
        channel::{ChangeChannelStatus, NewChannel, UpdateChannel},
        device::{ChangeDeviceStatus, NewDevice, UpdateDevice},
        import::ImportedDevicePoints,
        point::{NewPoint, UpdatePoint},
    },
    error::NGError,
};
use chrono::{DateTime, Utc};
use serde::{de::Error as DeserializeError, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
};
use validator::Validate;

/// The admitted topology change and its complete requested objects.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ConfigurationChange {
    CreateChannel(Box<NewChannel>),
    DeleteChannel(i32),
    SetChannelStatus(ChangeChannelStatus),
    UpdateChannel(Box<UpdateChannel>),
    CreateDevices(Vec<NewDevice>),
    /// Bind points to their newly allocated device IDs in the same writer transaction.
    ImportDevicePoints(Vec<ImportedDevicePoints>),
    UpdateDevices(Vec<UpdateDevice>),
    DeleteDevices(Vec<i32>),
    SetDeviceStatus(ChangeDeviceStatus),
    CreatePoints(Vec<NewPoint>),
    UpdatePoints(Vec<UpdatePoint>),
    DeletePoints(Vec<i32>),
    CreateActions(Vec<NewAction>),
    UpdateActions(Vec<UpdateAction>),
    DeleteActions(Vec<i32>),
}

/// Heap backing and visited items for one transferred, typed configuration payload.
#[derive(Default)]
pub struct ConfigurationFootprint {
    /// Allocations retained by the concrete command graph.
    pub bytes: usize,
    /// Rows and JSON nodes visited while validating and writing it.
    pub work: usize,
}

/// Maximum UTF-8 byte length of a persisted activation diagnostic.
pub const MAX_ACTIVATION_ERROR_BYTES: usize = 4096;

/// An invalid persisted configuration state or revision.
#[derive(Debug, thiserror::Error)]
pub enum InvalidStoredConfiguration {
    #[error("configuration revision must be a positive signed 64-bit integer")]
    Revision,
    #[error("applied configuration revision exceeds desired revision")]
    FutureAppliedRevision,
    #[error("active/disabled configuration must apply the desired revision")]
    MissingAppliedRevision,
    #[error("failed configuration requires a bounded nonempty diagnostic")]
    InvalidFailureDiagnostic,
    #[error("only failed configuration may carry a diagnostic")]
    UnexpectedDiagnostic,
}

/// Explicit activation is bound to the desired revision displayed to the operator.
#[derive(Debug, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActivateRequest {
    /// Canonical positive decimal revision; never a JavaScript number.
    pub expected_revision: ConfigurationRevision,
}

/// Canonical positive revision encoded as a decimal string on management boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigurationRevision(i64);

impl TryFrom<i64> for ConfigurationRevision {
    type Error = InvalidStoredConfiguration;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        if value <= 0 {
            return Err(InvalidStoredConfiguration::Revision);
        }
        Ok(Self(value))
    }
}

impl FromStr for ConfigurationRevision {
    type Err = NGError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .parse::<i64>()
            .ok()
            .filter(|revision| *revision > 0 && revision.to_string() == value)
            .map(Self)
            .ok_or_else(|| {
                NGError::ConfigurationError(
                    "revision must be a canonical positive decimal SQLite integer".into(),
                )
            })
    }
}
impl Display for ConfigurationRevision {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        self.0.fmt(output)
    }
}
impl From<ConfigurationRevision> for i64 {
    fn from(revision: ConfigurationRevision) -> Self {
        revision.0
    }
}
impl From<ConfigurationRevision> for u64 {
    fn from(revision: ConfigurationRevision) -> Self {
        revision.0 as u64
    }
}
impl Serialize for ConfigurationRevision {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for ConfigurationRevision {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

/// State of applying the persisted channel configuration to the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConfigurationState {
    /// Desired state is committed but has not been applied.
    Pending,
    /// An activation attempt is in progress for the desired revision.
    Activating,
    /// The desired enabled configuration was successfully installed.
    Active,
    /// The desired disabled configuration was successfully applied.
    Disabled,
    /// Activation failed; `applied_revision` remains historical evidence only.
    Failed,
}

impl ConfigurationState {
    /// Validate persisted state together with the revisions and failure diagnostic it governs.
    pub fn validate_stored(
        self,
        desired: i64,
        applied: Option<i64>,
        diagnostic: Option<&str>,
    ) -> Result<(), InvalidStoredConfiguration> {
        let desired = ConfigurationRevision::try_from(desired)?;
        let applied = applied.map(ConfigurationRevision::try_from).transpose()?;
        if applied.is_some_and(|revision| i64::from(revision) > i64::from(desired)) {
            return Err(InvalidStoredConfiguration::FutureAppliedRevision);
        }
        if matches!(self, Self::Active | Self::Disabled) && applied != Some(desired) {
            return Err(InvalidStoredConfiguration::MissingAppliedRevision);
        }
        match (self, diagnostic) {
            (Self::Failed, Some(error))
                if !error.trim().is_empty() && error.len() <= MAX_ACTIVATION_ERROR_BYTES =>
            {
                Ok(())
            }
            (Self::Failed, _) => Err(InvalidStoredConfiguration::InvalidFailureDiagnostic),
            (_, None) => Ok(()),
            (_, Some(_)) => Err(InvalidStoredConfiguration::UnexpectedDiagnostic),
        }
    }
}

/// Operator-facing configuration state with lossless decimal revision strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurationView {
    /// Channel owning the configuration.
    pub channel_id: i32,
    /// Desired revision, represented as a string to avoid JavaScript precision loss.
    pub desired_revision: String,
    /// Last successfully applied revision, if any.
    pub applied_revision: Option<String>,
    /// Configuration application state; this is not transport connection state.
    pub state: ConfigurationState,
    /// Bounded failure summary for the current desired revision.
    pub last_error: Option<String>,
    /// Last persisted configuration-state update.
    pub updated_at: DateTime<Utc>,
}
