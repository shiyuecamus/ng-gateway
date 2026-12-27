//! Admitted review, commit acknowledgement and current declaration projections.

use crate::management::{
    channel::{ChannelConfigurationView, ChannelPublicationView, Sha256Digest},
    commissioning::DraftChannelView,
};
use serde::Serialize;

/// Existing topology identity scheduled for removal by a complete replacement.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct RemovedEntityView<'a> {
    /// Existing entity class.
    pub kind: &'a str,
    /// Persisted entity ID.
    pub id: i32,
    /// Current display name.
    pub name: &'a str,
}

/// Complete reviewed proposal and its immutable preview identity.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct PublicationPreviewView<'a, Mapping, Removed, Contract> {
    /// Identity binding the proposal, target revision, and loaded executable.
    pub preview_digest: Sha256Digest,
    /// Current desired/applied state when reviewing a replacement.
    pub current_configuration: Option<ChannelConfigurationView<&'a str>>,
    /// Complete native mapping and source identities.
    pub mapping: Mapping,
    /// Retained device IDs in proposal order, absent for new devices.
    pub device_ids: &'a [Option<i32>],
    /// Retained point IDs in proposal order, absent for new points.
    pub point_ids: &'a [Option<i32>],
    /// Existing entities that the replacement would remove.
    pub removed: Removed,
    /// Documentary declarations reviewed for an MMS association.
    pub contract: Option<Contract>,
}

/// Declaration record for the current desired revision of one channel.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct PublicationRecordView<'a, Contract> {
    /// Immutable publication owning the current declaration.
    pub publication: ChannelPublicationView<&'a str>,
    /// Complete operator declarations with references to immutable originals.
    pub contract: Contract,
}

/// Normalized worksheet content. Neither a reviewed preview nor executable activation authority.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct WorksheetView<Acquisition> {
    /// Exact source selected by the operator.
    pub asset_digest: Sha256Digest,
    /// Previously reviewed non-secret driver settings.
    pub channel: DraftChannelView,
    /// All editable point, report, GOOSE and declaration selections.
    pub acquisition: Acquisition,
}
