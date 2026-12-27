//! What the operator reviewed, what was committed and what is running.

use super::{comparison::Document, Authority, DraftVersion};
use crate::domain::{configuration::ConfigurationState, driver::DriverArtifactIdentity};
use ng_gateway_models::commissioning::{ComparisonClass, ReviewReason};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};
use uuid::Uuid;

identifier!(
    /// A preview is valid only for its original owner, version and review period.
    PreviewId,"invalid preview identity"
);
identifier!(
    /// Stable idempotency identity shared by confirmation and result lookup.
    ChangeId,"invalid configuration change identity"
);

/// The reviewed proposal including its actual effects.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(transparent)]
pub struct ReviewDigest(pub [u8; 32]);

impl std::fmt::Display for ReviewDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl std::str::FromStr for ReviewDigest {
    type Err = crate::error::engineering::EngineeringError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut bytes = [0_u8; 32];
        if text.bytes().any(|b| b.is_ascii_uppercase())
            || hex::decode_to_slice(text, &mut bytes).is_err()
        {
            return Err(crate::error::engineering::EngineeringError::Integrity(
                "invalid preview digest",
            ));
        }
        Ok(Self(bytes))
    }
}

/// Commit request bytes, distinct from the reviewed proposal.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(transparent)]
pub struct IntentDigest(pub [u8; 32]);

/// Host and route dependencies captured during independent compilation.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(transparent)]
pub struct DependencyDigest(pub [u8; 32]);

/// Mutually exclusive installation plans. A rejected in-session update cannot
/// fall back to a disruptive plan without a fresh confirmation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activation {
    /// Persist a disabled channel.
    Disabled,
    /// Establish the first production association.
    Start,
    /// Update descriptors without changing protocol bindings.
    Metadata,
    /// Change the mapping inside the current association.
    InSession,
    /// Stop and replace the existing production association.
    Reconnect,
}

/// One independently addressable difference, without a secret-bearing driver payload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Difference {
    /// Original acquisition.
    pub source_id: Uuid,
    /// Frozen row number.
    pub ordinal: u32,
    /// Existing or explicitly associated point.
    pub existing_id: Option<i32>,
    /// Stable display key or command.
    pub key: String,
    /// Human-readable reason for the first conflict or warning.
    pub reason: ReviewReason,
}

/// A northward application that may consume data from this channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipient {
    /// Actual installed identity.
    pub id: i32,
    /// Operator-visible name. No plugin configuration is exposed.
    pub name: String,
    /// Installed protocol.
    pub plugin: String,
    /// Desired application generation.
    pub revision: i64,
    /// Last applied generation, independent of this change.
    pub applied: Option<i64>,
    /// Enabled configuration is not proof of delivery.
    pub enabled: bool,
    /// Includes new devices without amending the subscription.
    pub all_devices: bool,
}

/// Receipt of the authorized preview; only bounded summaries are kept here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Impact {
    /// Each page in this review is independently authenticated against the complete catalogue.
    pub comparison_digest: [u8; 32],
    /// Exact row counts per change category, separate from short display excerpts.
    pub breakdown: BTreeMap<ComparisonClass, u32>,
    /// The version at draft creation, even after concurrent non-overlapping edits.
    pub base_revision: Option<i64>,
    /// Revision explicitly chosen as the historical input to a new forward commit.
    pub restored_from: Option<i64>,
    /// The reviewed version has an immutable engineering original to re-verify.
    pub history_original: bool,
    /// Changes to installed device bindings, distinct from point and action edits.
    pub edited_devices: u32,
    /// Explicit device retirements required by the chosen version.
    pub removed_devices: u32,
    /// Required topology installation strategy.
    pub activation: Activation,
    /// The effective connection, acquisition or channel policy changes.
    pub channel_changed: bool,
    /// An original asset or its documentary binding changes.
    pub engineering_changed: bool,
    /// Number of RCBs the installed MMS driver will configure and interrogate.
    pub report_activation: u32,
    /// Number of independently qualified GOOSE subscriptions, never write targets.
    pub goose_subscriptions: u32,
    /// Expected head of the selected channel, absent on first creation.
    pub desired: Option<i64>,
    /// Live configuration revision if one was proven.
    pub applied: Option<i64>,
    /// Number of new devices.
    pub new_devices: u32,
    /// Number of new points.
    pub new_points: u32,
    /// Number of new commands or methods.
    pub new_actions: u32,
    /// Explicitly changed associations or fields.
    pub changed: u32,
    /// Existing points and actions kept intact.
    pub retained: u32,
    /// Items explicitly chosen for retirement.
    pub removed: u32,
    /// Read-only items with a definition but no observation.
    pub unobserved: u32,
    /// A target was selected for each of these explicit write or method grants.
    pub control_targets: u32,
    /// Unique rows that cannot be safely merged.
    pub conflict_count: u32,
    /// Original installed objects and their evaluated changes, capped for inline guidance.
    pub differences: Vec<Difference>,
    /// The first conflicts for inline navigation. Never a substitute for full validation.
    pub conflicts: Vec<Difference>,
    /// Applications potentially affected by the new configuration.
    pub applications: Vec<Recipient>,
    /// Existing execution grants retired in this transaction.
    pub retired_grants: u32,
    /// Existing feedback links made stale pending explicit review.
    pub stale_feedback: u32,
    /// Explicitly reviewed scope of disruptive updates.
    pub reconnect_channels: Vec<i32>,
}

/// The complete content and scope are verified again inside the protected submission.
#[derive(Debug, Clone)]
pub struct Preview {
    /// Unique identifier for this review.
    pub id: PreviewId,
    /// Original optimistic lock.
    pub version: DraftVersion,
    /// Hash of the enrolled channel, routes, driver, permissions and observation context.
    pub scope_digest: DependencyDigest,
    /// Canonical intent plus actual effects and scope.
    pub digest: ReviewDigest,
    /// Expiry of the authorization to confirm, in Unix milliseconds.
    pub expires_ms: i64,
    /// Admitted immutable pages are shared only until the writer finishes sealing them.
    pub document: Option<Arc<Document>>,
    /// Visible summary of the exact change.
    pub impact: Impact,
}

/// Stable identifier for an acknowledged user submission, separate from a control operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Confirmation {
    /// Client-issued change identifier used for response recovery.
    pub change_id: ChangeId,
    /// Draft revision originally reviewed.
    pub version: DraftVersion,
    /// Opaque host-issued preview identity.
    pub preview_id: PreviewId,
    /// Original checked digest.
    pub preview_digest: ReviewDigest,
    /// Exact sorted set of previously displayed disruptive channels.
    pub confirmed_reconnect_channels: Vec<i32>,
}

/// Specific conflicts are safe to show to the authenticated engineer. The
/// first rejected invariant is retained without exposing any endpoint material.
#[derive(Debug, Clone, Copy, Eq, PartialEq, thiserror::Error)]
pub enum Rejection {
    /// A revision moved before approval.
    #[error("the draft revision changed after review")]
    Revision,
    /// Another change already consumed this revision.
    #[error("this change or draft revision was already submitted")]
    AlreadySubmitted,
    /// Only the server clock establishes the review interval.
    #[error("the preview expired")]
    Expired,
    /// Regenerating a preview invalidates every outstanding confirmation.
    #[error("the preview was replaced")]
    Replaced,
    /// The confirmed digest must name this exact preview.
    #[error("the preview identity changed")]
    Review,
    /// The request cannot change after entering the commit queue.
    #[error("the submitted confirmation changed")]
    Intent,
    /// Concurrent authorization, route or dependency edits invalidate staging.
    #[error("the installed dependencies changed after review")]
    Dependencies,
    /// The prepared installation has different effects.
    #[error("the activation impact changed after review")]
    Impact,
    /// Conflicts must be resolved before installation.
    #[error("the preview still contains unresolved conflicts")]
    Conflicts,
    /// Empty installations create neither a receipt nor a version.
    #[error("the reviewed proposal contains no effective changes")]
    Empty,
    /// Added and removed channels are both a changed disruption scope.
    #[error("confirm exactly the reviewed reconnect channels")]
    Reconnect,
    /// The original source content or row selection was changed.
    #[error("the reviewed selection changed")]
    Selection,
    /// An identifier reserved during review was consumed by another writer.
    #[error("the reviewed identifier allocation changed")]
    Allocation,
    /// The materialized channel no longer matches the original topology.
    #[error("the original channel changed after review")]
    Topology,
}

impl From<Rejection> for crate::error::NGError {
    fn from(reason: Rejection) -> Self {
        match reason {
            Rejection::Empty => {
                Self::Engineering(crate::error::engineering::EngineeringError::Unchanged)
            }
            _ => Self::ConfigurationConflict(reason.to_string()),
        }
    }
}

/// Shared final binding for a network draft and a direct management edit.
pub struct ReviewBinding<'a> {
    /// Revision read by the engineer.
    pub version: DraftVersion,
    /// Opaque preview owner.
    pub preview: PreviewId,
    /// Hash of the exact reviewed impact.
    pub digest: ReviewDigest,
    /// First invalid millisecond.
    pub expires_ms: i64,
    /// The exact set of connections the operator saw.
    pub reconnect: &'a [i32],
}

impl ReviewBinding<'_> {
    /// Never replace an expired or stale argument with a new database value.
    pub fn check(&self, input: &Confirmation, now_ms: i64) -> Result<(), Rejection> {
        if self.expires_ms <= now_ms {
            return Err(Rejection::Expired);
        }
        if self.version != input.version {
            return Err(Rejection::Revision);
        }
        if self.preview != input.preview_id {
            return Err(Rejection::Replaced);
        }
        if self.digest != input.preview_digest {
            return Err(Rejection::Review);
        }
        if self.reconnect != input.confirmed_reconnect_channels {
            return Err(Rejection::Reconnect);
        }
        Ok(())
    }
}

impl Preview {
    /// Both the host before compilation and the writer before installation
    /// check authorization against the same review and effective proposal.
    pub fn check(&self, input: &Confirmation, now_ms: i64) -> Result<(), Rejection> {
        ReviewBinding {
            version: self.version,
            preview: self.id,
            digest: self.digest,
            expires_ms: self.expires_ms,
            reconnect: &self.impact.reconnect_channels,
        }
        .check(input, now_ms)?;
        if self.impact.conflict_count != 0 {
            return Err(Rejection::Conflicts);
        }
        if !self.impact.changed() {
            return Err(Rejection::Empty);
        }
        Ok(())
    }

    /// A fresh compilation is not a replacement preview. The resulting
    /// material must be identical to what the operator approved.
    pub fn verify_rebuild(&self, prepared: &Preview) -> Result<(), Rejection> {
        if self.version != prepared.version {
            return Err(Rejection::Revision);
        }
        if self.scope_digest != prepared.scope_digest {
            return Err(Rejection::Dependencies);
        }
        if self.impact != prepared.impact {
            return Err(Rejection::Impact);
        }
        if self.digest != prepared.digest {
            return Err(Rejection::Review);
        }
        Ok(())
    }
}

/// Current progress on one committed channel, distinct from historical success.
#[derive(Debug, Clone)]
pub struct ChannelResult {
    /// Actual durable channel ID.
    pub channel_id: i32,
    /// Desired version committed by this change.
    pub target_revision: i64,
    /// Current desired head or absent after a later deletion.
    pub desired: Option<i64>,
    /// Last durably acknowledged activation, never a connection guarantee.
    pub applied: Option<i64>,
    /// Current activation state.
    pub state: Option<ConfigurationState>,
    /// Last failure for the current attempt.
    pub diagnostic: Option<String>,
    /// Last registered attempt for this exact change, independent of newer channel revisions.
    pub verification: Option<super::verification::Summary>,
}

/// Current operator's access to verification for this receipt. Never persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceAccess {
    /// Only activation state and aggregate counts.
    Summary,
    /// View original observations and request another passive window.
    Samples,
    /// May also check a retained delivery through the registered read-only client.
    Readback,
}

/// The service evaluates authority after recovering the immutable change, even on replay.
pub struct AuthorizedReceipt {
    pub receipt: Receipt,
    pub evidence: EvidenceAccess,
}

/// A durable change can be queried even when its original HTTP reply was lost.
#[derive(Debug, Clone)]
pub struct Receipt {
    /// Original form permission. A discovery publication requires its own publishing grant.
    pub edit: Option<crate::domain::configuration::edit::Operation>,
    /// Unambiguous change identifier.
    pub change_id: ChangeId,
    /// Confirmed draft and revision.
    pub version: DraftVersion,
    /// Transaction timestamp in Unix milliseconds.
    pub committed_ms: i64,
    /// Hash of the complete, canonical confirmation. Never exposed as authorization.
    pub intent_digest: IntentDigest,
    /// Separate outcomes for every affected channel.
    pub channels: Vec<ChannelResult>,
}

/// Facts obtained from the original host, independently of the browser and the database.
#[derive(Debug, Clone)]
pub struct ReviewContext {
    /// Current authorization. Rechecked inside the writer.
    pub authority: Authority,
    /// Exact editor snapshot.
    pub version: DraftVersion,
    /// Currently loaded driver image.
    pub driver: DriverArtifactIdentity,
    /// Actual host incarnation; preview grants do not survive a restart.
    pub boot: Uuid,
    /// Installed revision, configuration epoch and session epoch if present.
    pub installed: Option<(u64, u64, u64)>,
    /// True only when the exact active driver can swap this type of binding.
    pub in_session: bool,
}

impl Impact {
    /// A display-only review with no production effect must never increment a revision.
    pub fn changed(&self) -> bool {
        self.channel_changed
            || self.engineering_changed
            || self.desired.is_none()
            || self.edited_devices != 0
            || self.removed_devices != 0
            || self.new_devices != 0
            || self.new_points != 0
            || self.new_actions != 0
            || self.changed != 0
            || self.removed != 0
    }
}
