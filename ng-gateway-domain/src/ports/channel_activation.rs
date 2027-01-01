//! Installed activation state for each durable channel revision.

use crate::{
    domain::{
        configuration::ConfigurationView,
        control::access::{Access, Address, Grant, SetAccess},
    },
    error::{storage::StorageError, NGError, NGResult},
};
use async_trait::async_trait;
use ng_gateway_models::identity::ConfigurationRevision;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Buffer};
use std::{
    error::Error,
    fmt::{Display, Formatter, Result as FmtResult},
};
use uuid::Uuid;

/// The exact attempt is bound to one writer lifetime and configuration revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attempt {
    /// Runtime owner generated when the installation was opened.
    pub boot_id: Uuid,
    /// Installed channel.
    pub channel_id: i32,
    /// Durable target revision.
    pub revision: u64,
    /// Positive, strictly increasing within the same revision.
    pub number: u64,
}

/// Durable proof returned only for the latest attempt on the current boot and revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationProgress {
    /// The original attempt is still open.
    Installing,
    /// Physical installation has completed and an acknowledgement is still owed.
    Confirming,
    /// The same attempt needs an explicit confirmation retry.
    Blocked,
    /// Active and applied were committed together with the matching terminal receipt.
    Active,
    /// The original Active transaction committed but grant publication has not completed.
    AwaitingGrants,
    /// A disabled installation was acknowledged.
    Disabled,
    /// A known installation failure was acknowledged.
    Failed,
}

/// The runtime outcome to record for an exact desired revision.
pub enum ActivationUpdate<'a> {
    /// The runtime is applying the committed revision.
    Activating,
    /// Installation has returned successfully. Only its confirmation remains.
    Confirming(Attempt),
    /// Keep the exact installed owner fenced for an explicit confirmation retry.
    Blocked(Attempt, &'a str),
    /// The installed owner could not publish its grants, including after a lost Active reply.
    PublicationBlocked(Attempt, &'a str),
    /// The corresponding runtime ceased to exist. A fresh operator approval is required.
    Retired(Attempt, &'a str),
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

/// A channel grant set can only authorize its installed revision.
pub struct Grants {
    /// Exact current channel revision.
    pub revision: ConfigurationRevision,
    /// Ordered and physically admitted at original catalog load.
    pub entries: Buffer<Grant>,
    original: ByteBudget,
    maximum: usize,
}

impl Grants {
    /// Bind a complete activation read to the exact writer domain and work ceiling.
    pub fn new(
        revision: ConfigurationRevision,
        mut entries: Buffer<Grant>,
        original: ByteBudget,
        maximum: usize,
    ) -> NGResult<Self> {
        if entries.len() > maximum {
            return Err(NGError::DataAdmission);
        }
        entries.sort_unstable();
        Ok(Self {
            revision,
            entries,
            original,
            maximum,
        })
    }

    /// Replace the complete reviewed application set for one point or action.
    /// The caller holds the installed channel and the application publication gate.
    /// The sorted target span is located twice by key, never by a full-channel scan.
    pub fn replace_target(&mut self, approved: &Access, enabled: bool) -> NGResult<bool> {
        if self.revision != approved.revision
            || approved
                .applications
                .windows(2)
                .any(|pair| pair[0].id >= pair[1].id)
        {
            return Err(NGError::ConfigurationConflict(
                "stale or unordered grant projection".into(),
            ));
        }
        let Address {
            device_id, target, ..
        } = approved.address;
        let key = (device_id, target);
        let begin = self
            .entries
            .partition_point(|row| (row.device_id, row.target) < key);
        let end = self
            .entries
            .partition_point(|row| (row.device_id, row.target) <= key);
        let grants = approved
            .applications
            .iter()
            .filter(|app| enabled && app.granted)
            .map(|app| Grant {
                device_id,
                target,
                app_id: app.id,
                app_revision: app.revision,
            });
        let count = grants.clone().count();
        if count > SetAccess::MAX_APPLICATIONS || (count != 0 && approved.feedback_stale) {
            return Err(NGError::ConfigurationConflict(
                "unverified application grants".into(),
            ));
        }
        if self.entries[begin..end].iter().copied().eq(grants.clone()) {
            return Ok(false);
        }

        let previous = end - begin;
        let needed = (self.entries.len() - previous)
            .checked_add(count)
            .filter(|n| *n <= self.maximum)
            .ok_or(NGError::DataAdmission)?;
        if needed == 0 {
            self.entries = Buffer::default();
            return Ok(true);
        }
        // Admit all growth before touching any live row. The original charge
        // remains until the replacement backing has been acquired.
        if needed > self.entries.capacity() {
            let capacity = self
                .entries
                .capacity()
                .saturating_mul(2)
                .max(16)
                .max(needed)
                .min(self.maximum);
            self.entries.try_grow_capacity(&self.original, capacity)?;
        }
        if count > previous {
            for grant in grants.clone().skip(previous) {
                self.entries.try_push_with(|| grant)?;
            }
            self.entries[end..].rotate_right(count - previous);
        } else if count < previous {
            self.entries.try_remove_range(begin + count..end)?;
        }
        // Equal-size changes touch exactly the existing range. A growing
        // suffix is already in order after the rotation.
        for (row, grant) in self.entries[begin..begin + count.min(previous)]
            .iter_mut()
            .zip(grants)
        {
            *row = grant;
        }
        Ok(true)
    }
}

/// Query and update applied channel revisions on the installed catalog.
#[async_trait]
pub trait ChannelActivationStore: Send + Sync {
    /// Compile the explicit per-target grants for this active configuration.
    async fn grants(&self, channel_id: i32, revision: u64) -> NGResult<Grants>;

    /// Read the exact current revision and activation outcome as a domain view.
    async fn view(&self, channel_id: i32) -> NGResult<Option<ConfigurationView>>;

    /// Inspect the exact boot and attempt together with desired and applied in one snapshot.
    async fn progress(&self, attempt: Attempt) -> NGResult<ActivationProgress>;

    /// Apply the original CAS and outcome requirements for this revision.
    async fn update(
        &self,
        channel_id: i32,
        desired: u64,
        outcome: ActivationUpdate<'_>,
    ) -> Result<Attempt, ActivationWriteError>;
}
