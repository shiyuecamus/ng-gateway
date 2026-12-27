//! Explicit engineering publication intent, separated from the committed topology.

use crate::management::channel::ChannelConnectionPolicyRequest;
#[cfg(test)]
use schemars::{Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Create a new channel or replace exactly the reviewed desired revision.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PublicationTarget<Revision> {
    /// Allocate a new channel identity within the publication transaction.
    Create {},
    /// Extend the selected channel at a known revision.
    Extend {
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
#[derive(Deserialize, Serialize)]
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

/// Read the declaration record owned by the identified channel.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ContractChannel {
    /// Existing channel whose current revision is examined.
    pub channel_id: i32,
}

/// Frozen worksheet provenance. This is never a request for an online capture.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorksheetSource {
    /// Explicitly staged selection on this draft.
    Draft,
    /// Existing publication matching the exact installed channel revision.
    Installed,
}

/// Origin selection for the worksheet belonging to a versioned draft path.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WorksheetQuery {
    /// No automatic fallback between a staged and an installed selection.
    pub origin: WorksheetSource,
}
