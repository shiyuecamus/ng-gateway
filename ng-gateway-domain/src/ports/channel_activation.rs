//! Installed activation state for each durable channel revision.

use crate::{
    domain::{configuration::ConfigurationView, control::access::Grants},
    error::{storage::StorageError, NGError, NGResult},
};
use async_trait::async_trait;
use std::{
    error::Error,
    fmt::{Display, Formatter, Result as FmtResult},
};

/// The exact attempt is bound to one writer lifetime and configuration revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attempt {
    /// Runtime owner generated when the installation was opened.
    pub boot_id: uuid::Uuid,
    /// Installed channel.
    pub channel_id: i32,
    /// Durable target revision.
    pub revision: u64,
    /// Positive, strictly increasing within the same revision.
    pub number: u64,
}

/// The runtime outcome to record for an exact desired revision.
pub enum ActivationUpdate<'a> {
    /// The runtime is applying the committed revision.
    Activating,
    /// The enabled configuration is applied and collecting.
    Active(Attempt),
    /// The disabled configuration is applied.
    Disabled(Attempt),
    /// The requested revision failed with this bounded diagnostic.
    Failed(Attempt, &'a str),
    /// The candidate was rejected before runtime installation could start.
    Invalid(&'a str),
}

/// Carry the original activation failure through the store's runtime port.
#[derive(Debug)]
pub struct ActivationWriteError(NGError);

impl From<NGError> for ActivationWriteError {
    fn from(error: NGError) -> Self {
        Self(error)
    }
}

impl From<ActivationWriteError> for NGError {
    fn from(error: ActivationWriteError) -> Self {
        error.0
    }
}

impl Display for ActivationWriteError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        match &self.0 {
            NGError::StorageError(StorageError::DBError(error)) => Display::fmt(error, formatter),
            NGError::ConfigurationConflict(reason) | NGError::ConfigurationError(reason) => {
                formatter.write_str(reason)
            }
            other => Display::fmt(other, formatter),
        }
    }
}

impl Error for ActivationWriteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

/// Query and update applied channel revisions on the installed catalog.
#[async_trait]
pub trait ChannelActivationStore: Send + Sync {
    /// Compile the explicit per-target grants for this active configuration.
    async fn grants(&self, channel_id: i32, revision: u64) -> NGResult<Grants>;

    /// Read the exact current revision and activation outcome as a domain view.
    async fn view(&self, channel_id: i32) -> NGResult<Option<ConfigurationView>>;

    /// Apply the original CAS and outcome requirements for this revision.
    async fn update(
        &self,
        channel_id: i32,
        desired: u64,
        outcome: ActivationUpdate<'_>,
    ) -> Result<Attempt, ActivationWriteError>;
}
