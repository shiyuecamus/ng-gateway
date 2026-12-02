//! The management input and view of a two-source engineering comparison.

#[cfg(test)]
mod wire;

use super::{
    asset::AssetInfoView,
    browse::declaration::{
        DataDeclarationView, ReportDataSetView, ReportEvidenceView, ReportKindView, VariableView,
    },
};
use serde::{Deserialize, Serialize};

/// One immutable asset and server selected for comparison.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AssetSelection<Digest> {
    /// Exact SHA-256 identity of the original source.
    #[cfg_attr(test, schemars(with = "crate::management::channel::Sha256Digest"))]
    pub digest: Digest,
    /// Server position in this source graph.
    pub server: usize,
}

/// Compare two original sources over an explicit set of MMS domains.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ComparisonRequest<Digest, Status> {
    /// Asset providing the declarations.
    pub declaration: AssetSelection<Digest>,
    /// Asset providing observations made by the host.
    pub observation: AssetSelection<Digest>,
    /// Exact domains selected from both sources.
    #[serde(deserialize_with = "super::request::capture_domains")]
    #[cfg_attr(test, schemars(schema_with = "super::request::domains_schema"))]
    pub domains: Vec<String>,
    /// Empty selects all outcomes while leaving the complete summary unchanged.
    pub statuses: Vec<Status>,
    /// Number of matching facts preceding this page.
    pub offset: usize,
    /// Maximum matching facts in this page.
    pub limit: usize,
}

/// Agreement describes only one fact; it never grants conformance or control authority.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ComparisonStatusView {
    Agreement,
    Conflict,
    DeclaredOnly,
    ObservedOnly,
    Unknown,
}

/// Orthogonal facts retain their own conflicts and unknown evidence.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ComparisonReasonView {
    Representation,
    ArrayDimensions,
    IedName,
    DeviceEdition,
    LogicalNodeClass,
    InstanceValues,
    AccessRights,
    DataObjectCdc,
    Transience,
    EnumerationLabels,
    ValueKind,
    ChangeTriggers,
    DefaultValues,
    ArrayPacking,
    StructurePacking,
    Presence,
    OrderedMembers,
    Member,
    ReportKind,
    ReportId,
    ReportDataSet,
    ConfigurationRevision,
    ReportOptions,
    ReportTriggers,
    BufferTime,
    IntegrityPeriod,
    ReportAllocation,
}

/// Exact identity components and ordered member slot, without display-text parsing.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ComparisonLocationView<'a> {
    pub domain: &'a str,
    pub logical_node: Option<&'a str>,
    pub functional_constraint: Option<&'a str>,
    pub path: &'a [String],
    pub member_index: Option<usize>,
}

/// Complete bounded per-fact evidence; large source directories remain browsable by digest.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ComparisonEvidenceView<'a, Dimensions, Alternate> {
    Text {
        value: Option<&'a str>,
    },
    Boolean {
        value: Option<bool>,
    },
    Representation {
        definition: DataDeclarationView<'a>,
    },
    Dimensions {
        axes: Dimensions,
    },
    DeclarationValues {
        count: Option<usize>,
    },
    Enumeration {
        type_id: &'a str,
        label_count: usize,
    },
    ChangeTriggers {
        data_change: bool,
        quality_change: bool,
        data_update: bool,
    },
    DataSet {
        member_count: usize,
    },
    Member {
        variable: VariableView<'a, Alternate>,
    },
    Report {
        report_kind: ReportKindView,
        report_id: Option<&'a str>,
        data_set: Option<ReportDataSetView<'a>>,
        conf_rev: u32,
        buffer_time_ms: u32,
        integrity_period_ms: u32,
        options: ComparisonReportOptionsView,
        triggers: ComparisonReportTriggersView,
        evidence: ReportEvidenceView<'a>,
    },
}

/// Native options observed or declared for one report.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ComparisonReportOptionsView {
    pub sequence_number: bool,
    pub report_time_stamp: bool,
    pub reason_for_inclusion: bool,
    pub data_set_name: bool,
    pub data_reference: bool,
    pub entry_id: bool,
    pub conf_rev: bool,
    pub buffer_overflow: Option<bool>,
}

/// Triggers associated with this exact report control block.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ComparisonReportTriggersView {
    pub data_change: bool,
    pub quality_change: bool,
    pub data_update: bool,
    pub integrity: bool,
    pub general_interrogation: Option<bool>,
}

/// One fact with separate declaration and observation evidence.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ComparisonFindingView<'a, Evidence> {
    pub location: ComparisonLocationView<'a>,
    pub status: ComparisonStatusView,
    pub reason: ComparisonReasonView,
    pub declaration: Option<Evidence>,
    pub observation: Option<Evidence>,
}

/// Counts cover all compared facts, independently of the accepted result page.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ComparisonSummaryView {
    pub agreement: usize,
    pub conflict: usize,
    pub declared_only: usize,
    pub observed_only: usize,
    pub unknown: usize,
}

/// Both original digests and capture provenance stay inseparable from the diagnostic.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ComparisonPageView<'a, Findings> {
    pub declaration: AssetInfoView<'a>,
    pub observation: AssetInfoView<'a>,
    pub declaration_server: usize,
    pub observation_server: usize,
    pub domains: &'a [String],
    pub summary: ComparisonSummaryView,
    pub total: usize,
    pub total_facts: usize,
    pub offset: usize,
    pub findings: Findings,
}
