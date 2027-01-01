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
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    identity::{ChannelId, ConfigurationRevision},
};
use ng_gateway_sdk::ingress::IngressGeneration;
use serde::{Deserialize, Serialize};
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
    #[error("only a failed or blocked configuration may carry a diagnostic")]
    UnexpectedDiagnostic,
}

/// Explicit activation is bound to the desired revision displayed to the operator.
#[derive(Debug, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActivateRequest {
    /// Canonical positive decimal revision; never a JavaScript number.
    pub expected_revision: ConfigurationRevision,
    /// A receipt retry never permits physical activation.
    pub recovery: ActivationRecovery,
}

/// Explicit operator decision for an installed or failed channel.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ActivationRecovery {
    /// Retry the original installation receipt without invoking the driver.
    Confirm,
    /// Authorize installation of the saved configuration including a new session.
    Reconnect,
}

/// Captured from a single installed channel under its connection fence.
/// An offline channel still has a configuration epoch and no active connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct InstalledProjection {
    channel: ChannelId,
    revision: ConfigurationRevision,
    config_epoch: ConfigEpoch,
    session_epoch: Option<SessionEpoch>,
}

impl InstalledProjection {
    /// All four coordinates belong to one installed instance.
    pub fn new(
        channel: ChannelId,
        revision: ConfigurationRevision,
        config_epoch: ConfigEpoch,
        session_epoch: Option<SessionEpoch>,
    ) -> Self {
        Self {
            channel,
            revision,
            config_epoch,
            session_epoch,
        }
    }

    /// Whether a connection attempt is still live.
    pub fn has_session(self) -> bool {
        self.session_epoch.is_some()
    }

    /// Validate both the selected channel and the ordering of the incoming revision.
    pub fn extending(
        self,
        channel: ChannelId,
        next: ConfigurationRevision,
    ) -> Result<(ConfigurationRevision, IngressGeneration), NGError> {
        if self.channel != channel || self.revision >= next {
            return Err(NGError::ConfigurationConflict(
                "extension belongs to another channel or revision".into(),
            ));
        }
        let session_epoch = self
            .session_epoch
            .ok_or_else(|| NGError::ConfigurationConflict("installed session closed".into()))?;
        Ok((
            self.revision,
            IngressGeneration {
                config_epoch: self.config_epoch,
                session_epoch,
            },
        ))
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
    /// Runtime installation completed and its original owner is confirming the revision.
    Confirming,
    /// Automatic confirmation stopped. Only the original owner can finish this installation.
    Blocked,
    /// The desired enabled configuration was successfully installed.
    Active,
    /// The desired disabled configuration was successfully applied.
    Disabled,
    /// Activation failed; `applied_revision` remains historical evidence only.
    Failed,
}

impl ConfigurationState {
    /// An original in-memory confirmation can require operator recovery even
    /// when the database could not accept its blocked diagnostic.
    pub const UNPUBLISHED: &'static str =
        "Installed revision awaits confirmation and grant publication";

    /// Validate persisted state together with the revisions and failure diagnostic it governs.
    pub fn validate_stored(
        self,
        desired: i64,
        applied: Option<i64>,
        diagnostic: Option<&str>,
    ) -> Result<(), InvalidStoredConfiguration> {
        let desired = ConfigurationRevision::try_from(desired)
            .map_err(|_| InvalidStoredConfiguration::Revision)?;
        let applied = applied
            .map(ConfigurationRevision::try_from)
            .transpose()
            .map_err(|_| InvalidStoredConfiguration::Revision)?;
        if applied.is_some_and(|revision| i64::from(revision) > i64::from(desired)) {
            return Err(InvalidStoredConfiguration::FutureAppliedRevision);
        }
        if matches!(self, Self::Active | Self::Disabled) && applied != Some(desired) {
            return Err(InvalidStoredConfiguration::MissingAppliedRevision);
        }
        match (self, diagnostic) {
            (Self::Failed | Self::Blocked, Some(error))
                if !error.trim().is_empty() && error.len() <= MAX_ACTIVATION_ERROR_BYTES =>
            {
                Ok(())
            }
            (Self::Failed | Self::Blocked, _) => {
                Err(InvalidStoredConfiguration::InvalidFailureDiagnostic)
            }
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
