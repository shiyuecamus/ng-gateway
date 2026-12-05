//! Explicit engineering publication intent, separated from the committed topology.

use crate::management::channel::ChannelConnectionPolicyRequest;
#[cfg(test)]
use schemars::{Schema, SchemaGenerator};
use serde::Deserialize;
use serde_json::Value;

/// Create a new channel or replace exactly the reviewed desired revision.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PublicationTarget<Revision> {
    /// Allocate a new channel identity within the publication transaction.
    Create {},
    /// Replace the complete topology of the selected channel.
    Replace {
        /// Channel being replaced.
        channel_id: i32,
        /// Positive exact desired revision used in the preview.
        #[cfg_attr(test, schemars(schema_with = "super::super::request::revision_schema"))]
        base_revision: Revision,
    },
}

/// Reviewed channel settings and the native driver's connection configuration.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PublicationChannel<Status, ReportMode> {
    /// Operator's channel name.
    pub name: String,
    /// Existing driver selection.
    pub driver_id: i32,
    /// Explicit activation intent.
    #[cfg_attr(test, schemars(schema_with = "binary_code"))]
    pub status: Status,
    /// Polling period in milliseconds if the selected mode requires one.
    pub period: Option<u32>,
    /// Report-on-change or report-always selection.
    #[cfg_attr(test, schemars(schema_with = "binary_code"))]
    pub report_type: ReportMode,
    /// Exact timeouts and retry settings in the management representation.
    pub connection_policy: ChannelConnectionPolicyRequest,
    /// Driver-owned transport and association options.
    #[cfg_attr(test, schemars(with = "crate::management::schema::JsonValue"))]
    pub connection_config: Value,
}

#[cfg(test)]
pub(super) fn binary_code(_: &mut SchemaGenerator) -> Schema {
    schemars::json_schema!({"type": "integer", "enum": [0, 1]})
}

/// Actual publication requests are either for one MMS association or a GOOSE source group.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "protocol", rename_all = "snake_case", deny_unknown_fields)]
pub enum PublicationAcquisition<Mms, Goose, Contract> {
    /// Reviewed polling/report mappings and their exact IED declaration payload.
    Mms {
        /// Complete MMS mapping request.
        mapping: Mms,
        /// Exact documentary declarations for the selected association.
        contract: Box<Contract>,
    },
    /// Complete native read-only mappings for the selected source group.
    Goose {
        /// Complete GOOSE mapping request.
        mapping: Goose,
    },
}

/// A complete proposal is re-evaluated using the same authority at preview and commit.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PublicationRequest<Target, Channel, Acquisition> {
    /// Create or exact-revision replacement.
    pub target: Target,
    /// Reviewed channel settings.
    pub channel: Channel,
    /// Complete protocol-specific mapping.
    pub acquisition: Acquisition,
}

/// A publish operation accepts the exact proposal and its previously reviewed identity.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PublishRequest<Proposal, Digest> {
    /// Reviewed proposal to recompute before committing.
    pub proposal: Proposal,
    /// Identity of the complete admitted preview.
    #[cfg_attr(test, schemars(with = "crate::management::channel::Sha256Digest"))]
    pub preview_digest: Digest,
}

/// Read the declaration record owned by the identified channel.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ContractChannel {
    /// Existing channel whose current revision is examined.
    pub channel_id: i32,
}
