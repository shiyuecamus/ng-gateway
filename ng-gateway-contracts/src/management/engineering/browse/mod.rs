//! Management request and view roots for bounded engineering browsing.

pub mod declaration;
pub mod location;

#[cfg(test)]
mod wire;

use self::declaration::{
    DataDeclarationView, ReportDataSetView, ReportEvidenceView, ReportKindView, VariableView,
};
use crate::management::channel::Sha256Digest;
use serde::Serialize;

/// Only metadata appropriate to the actual node role is serialized.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowseDeclarationView<'a, Components, Projections, Dimensions, Alternate> {
    /// List cardinality and actual deletability, with unknown live properties left absent.
    DataSet { observed_deletable: Option<bool> },
    /// RCB nameplate; effective live RptID and reservation still require explicit review.
    ReportControl {
        report_kind: ReportKindView,
        report_id: Option<&'a str>,
        evidence: ReportEvidenceView<'a>,
        conf_rev: u32,
        data_set: Option<ReportDataSetView<'a>>,
    },
    /// Ordered native slot identity, without synthetic gateway point IDs.
    DataSetMember {
        member_index: usize,
        variable: VariableView<'a, Alternate>,
    },
    /// AP name, with addresses available through the typed next location.
    AccessPoint,
    /// An exact ConnectedAP address ordinal within the selected AP.
    NetworkAddress { index: usize },
    /// One exact address parameter, including unrecognized vendor P types.
    AddressParameter { value: &'a str },
    /// Effective MMS domain and independently optional declared ldInst.
    LogicalDevice {
        domain: &'a str,
        declared_instance: Option<&'a str>,
    },
    /// Exact LN name and declared class.
    LogicalNode { declared_class: Option<&'a str> },
    /// One data declaration or concrete array element; zero is never absent.
    Data {
        /// Effective MMS domain, not reconstructed from displayed LD text.
        domain: &'a str,
        /// Complete native path with explicit array element selections.
        path: Components,
        /// Inherited FC; absent for data-object containers.
        functional_constraint: Option<&'a str>,
        /// All evidenced FCs; a multi-FC scalar needs an explicit mapping choice.
        functional_constraints: &'a [String],
        /// Actual local wire order and packing, empty when only SCL was supplied.
        projections: Projections,
        /// Native declaration semantics, independent of SDK point categories.
        definition: DataDeclarationView<'a>,
        /// Complete compact dimensions, retained for whole arrays and selected elements.
        array_dimensions: Dimensions,
        /// Selected outer-to-inner indices; a prefix still denotes a subarray.
        indices: &'a [u32],
    },
    /// A declared enum label with its exact ordinal; this is not a sample.
    EnumerationValue { ordinal: i32 },
}

/// One node with a validated next location; clients never invent native references.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct BrowseNodeView<'a, Declaration, Location> {
    /// Exact native name, enum label or displayed concrete array ordinal.
    pub name: &'a str,
    /// Metadata for the actual declaration role.
    pub declaration: Declaration,
    /// Established direct child count; unknown cardinality is not reported as zero.
    pub child_count: Option<usize>,
    /// Validated next location, absent for a leaf or an unestablished element range.
    pub target: Option<Location>,
}

/// One bounded page, retaining its complete source identity and request location.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct BrowsePageView<Location, Nodes> {
    /// Immutable original-source identity.
    pub digest: Sha256Digest,
    /// Location whose child sequence this response describes.
    pub location: Location,
    /// Total native children/elements, independent of returned page size.
    pub total: usize,
    /// Requested offset in that native sequence.
    pub offset: usize,
    /// Only the accepted bounded node page.
    pub nodes: Nodes,
}
