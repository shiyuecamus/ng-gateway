//! Boot engineering assets and operator-facing ingestion evidence.

use crate::web::WebResponse;
use crate::{authentication::AuthenticatedPrincipal, web::input::RequestInput};
use actix_web::{body::BoxBody, HttpRequest, HttpResponse, Responder};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use ng_gateway_error::web::{output_failure, WebError};
use ng_gateway_error::{engineering::EngineeringError, NGError, NGResult};
use ng_gateway_runtime::admission::output::{Buffer as OutputBuffer, Output};
use ng_gateway_sdk::engineering::{AssetDigest, NsdIdentity, NsdRole};
use serde::{
    de::{Error as DeserializeError, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize, Serializer,
};
use std::{
    fmt,
    io::{self, Write},
};

/// Original XML encoding; canonical parsing does not change asset identity.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum XmlEncoding {
    /// UTF-8, with or without its optional BOM.
    Utf8,
    /// UTF-16 little endian, with an explicit encoding or BOM.
    Utf16Le,
    /// UTF-16 big endian, with an explicit encoding or BOM.
    Utf16Be,
}

/// Source evidence is explicit; observations never carry a synthetic XML profile.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AssetSource {
    /// Opaque supporting material; its bytes establish neither an engineering model nor authority.
    /// The empty struct shape rejects extra fields that serde ignores on a tagged unit variant.
    Document {},
    Scl {
        profile: String,
        encoding: XmlEncoding,
    },
    /// Schema-validated NSD facts are derived from original bytes, never upload metadata.
    Nsd {
        schema: String,
        identity: NsdIdentity,
        encoding: XmlEncoding,
    },
    Mms {
        channel_id: i32,
        configuration_revision: crate::domain::configuration::ConfigurationRevision,
        capture_id: uuid::Uuid,
        configuration_epoch: String,
        association_epoch: String,
        started_at: DateTime<Utc>,
        completed_at: DateTime<Utc>,
        /// Required captured documentary facts; absence is explicit and never reads newer state.
        declarations: ng_gateway_sdk::engineering::CapturedDeclarationProvenance,
    },
}
impl AssetSource {
    /// Reject corrupted provenance before a catalog row or replay can become authoritative.
    pub fn validate(&self) -> Result<(), EngineeringError> {
        match self {
            Self::Document {} => Ok(()),
            Self::Scl { profile, .. }
                if matches!(profile.as_str(), "2003" | "2007B" | "2007B4" | "2007C5") =>
            {
                Ok(())
            }
            Self::Nsd {
                schema,
                identity,
                encoding,
            } if *encoding == XmlEncoding::Utf8 && identity.validate(schema).is_ok() => Ok(()),
            Self::Mms {
                channel_id,
                capture_id,
                configuration_epoch,
                association_epoch,
                started_at,
                completed_at,
                ..
            } if *channel_id > 0
                && !capture_id.is_nil()
                && completed_at >= started_at
                && [configuration_epoch, association_epoch]
                    .into_iter()
                    .all(|epoch| {
                        epoch
                            .parse::<u64>()
                            .is_ok_and(|value| value > 0 && value.to_string() == *epoch)
                    }) =>
            {
                Ok(())
            }
            _ => Err(EngineeringError::Integrity(
                "invalid immutable source provenance",
            )),
        }
    }
}

#[cfg(test)]
mod source_tests {
    use super::AssetSource;

    /// Document provenance never acquires an XML profile or an inferred device edition.
    #[test]
    fn supporting_document_source_is_explicit_and_rejects_forged_model_metadata(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let source: AssetSource = serde_json::from_value(serde_json::json!({"kind":"document"}))?;
        source.validate()?;
        assert_eq!(
            serde_json::to_value(source)?,
            serde_json::json!({"kind":"document"})
        );
        for field in ["profile", "edition", "associationEpoch"] {
            let mut value = serde_json::json!({"kind":"document"});
            value[field] = serde_json::json!("2.1");
            assert!(serde_json::from_value::<AssetSource>(value).is_err());
        }
        Ok(())
    }
}

/// Durable immutable source metadata, independent of desired/applied activation.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetInfo {
    /// Original source bytes' content identity.
    pub digest: AssetDigest,
    /// Exact original byte length.
    pub size_bytes: u64,
    /// Exact declared XML metadata or host-captured observational provenance.
    pub source: AssetSource,
    /// Authenticated importer recorded by the host.
    pub imported_by: String,
    /// Catalog commit time in UTC, not a field/source timestamp.
    pub created_at: DateTime<Utc>,
}

/// Original source bytes retain their admission owner and exact source kind.
pub struct EngineeringOriginal {
    pub source: AssetSource,
    pub bytes: Bytes,
}

/// Bounded server-selection page from one compiled source asset.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetPreview {
    /// Source metadata whose digest binds every selection on this page.
    pub asset: AssetInfo,
    /// Total server models in the complete immutable graph.
    pub total_servers: usize,
    /// Offset of the returned server page.
    pub offset: usize,
    /// Bounded page of declared server identities.
    pub servers: Vec<ServerPreview>,
}

/// Declared server selection metadata; no live connection is required.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerPreview {
    /// Stable zero-based server position within the digest-bound graph.
    pub index: usize,
    /// Declared identity remains distinct from verified physical identity.
    pub ied_name: Option<String>,
    /// Access points sharing this owner; detailed selections are paginated separately.
    pub access_point_count: usize,
    /// Number of logical-device definitions.
    pub logical_device_count: usize,
    /// Number of logical-node definitions.
    pub logical_node_count: usize,
    /// Number of report-control instances.
    pub report_count: usize,
    /// Number of GOOSE declarations; presence does not enable capture or trust.
    pub goose_count: usize,
}

/// Ingestion availability and limits exposed before consuming an HTTP body.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineeringStatus {
    /// Source storage and historical model browsing are independently usable.
    pub store_available: bool,
    /// Opaque material needs the durable store but no XML validator or live connection.
    pub document_import_available: bool,
    /// XML ingestion additionally requires the trusted validator.
    pub scl_import_available: bool,
    /// NSD ingestion additionally requires the pinned independent schema dialect.
    pub nsd_import_available: bool,
    /// Live capture additionally requires the actual runtime observation port.
    pub mms_capture_available: bool,
    /// Complete source preflight requires the durable store and real SCL validator.
    pub goose_source_plan_available: bool,
    /// Bounded diagnostic reason for unavailable ingestion.
    pub unavailable_reason: Option<String>,
    /// Maximum original and canonical XML bytes per import.
    pub max_input_bytes: usize,
    /// Count budget applied to uploads and owned parse jobs.
    pub max_jobs: usize,
    /// Maximum nodes accepted in each preview or browse page.
    pub max_page_nodes: usize,
    /// Conservative encoded response budget, charged before each allocation.
    pub max_browse_bytes: usize,
    /// Complete mapping point admission, independent of browse page size.
    pub max_mapping_points: usize,
    /// Complete mapping/request byte boundary used by publication endpoints.
    pub max_mapping_bytes: usize,
    /// Independent complete source-plan scratch/output ceiling.
    pub max_source_bytes: usize,
    /// Cumulative source relationship and complete type traversal bound.
    pub max_source_work: usize,
}

/// One native component with ordered indices for all selected anonymous dimensions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeComponent {
    /// Exact declaration name, without interpreting dots as path separators.
    pub name: String,
    /// Empty selects the whole declaration; a prefix selects a remaining subarray.
    #[serde(deserialize_with = "bounded_indices")]
    pub indices: Vec<u32>,
}

/// Reject oversized index vectors while decoding, before admitting the next element.
fn bounded_indices<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u32>, D::Error> {
    struct Indices;
    impl<'de> Visitor<'de> for Indices {
        type Value = Vec<u32>;
        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("at most 64 ordered array indices")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
            let mut indices = Vec::new();
            while let Some(index) = sequence.next_element::<u32>()? {
                if indices.len() == 64 {
                    return Err(A::Error::custom("array index path exceeds 64 dimensions"));
                }
                indices.push(index);
            }
            Ok(indices)
        }
    }
    deserializer.deserialize_seq(Indices)
}

/// One compact outer-to-inner axis of a native array declaration.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArrayDimension {
    /// Cardinality of this exact axis, without expanding its elements.
    pub count: Option<u32>,
    /// Observed MMS packing; absent when the source establishes only SCL declarations.
    pub packed: Option<bool>,
    /// Exact symbolic reference and its retained declaration evidence, when present.
    pub count_reference: Option<CountReference>,
}

/// Count evidence cannot establish a runtime value or write permission.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CountReference {
    /// DA/BDA name within the same source type definition.
    pub name: String,
    /// Origin or unresolved condition of the array cardinality.
    pub resolution: CountResolution,
    /// Uniform value kind of the underlying declared count evidence.
    pub value_kind: Option<String>,
}

/// Known origins and unknown conditions are separate wire values.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CountResolution {
    /// Template values establish the cardinality.
    TemplateDefault,
    /// Instance overrides establish the cardinality.
    InstanceOverride,
    /// Defaults and overrides establish the same cardinality.
    TemplateAndInstance,
    /// At least one represented instance has no cardinality value.
    MissingValue,
    /// Active setting-group selection is unavailable.
    SettingGroupDependent,
    /// Indexed instances cannot establish one uniform native element type.
    NonUniformInstances,
}

/// Typed location in one digest-bound engineering graph.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum BrowseLocation {
    /// Native data-set directory under an exact LN owner.
    DataSets {
        server: usize,
        domain: String,
        logical_node: String,
    },
    /// Declared RCB instances under one exact logical node.
    ReportControls {
        server: usize,
        domain: String,
        logical_node: String,
    },
    /// Native ordered membership of one exact declared data set, including repetitions.
    DataSetMembers {
        server: usize,
        domain: String,
        logical_node: String,
        data_set: String,
    },
    /// List APs that share one declared server owner.
    AccessPoints { server: usize },
    /// List ConnectedAP addresses for an exact AP, preserving subnetwork order.
    NetworkAddresses { server: usize, access_point: String },
    /// List exact P type/value pairs from one ConnectedAP address.
    AddressParameters {
        server: usize,
        access_point: String,
        network: usize,
    },
    /// List logical devices in one server, preserving declared order.
    LogicalDevices { server: usize },
    /// List logical nodes in the exact effective MMS domain.
    LogicalNodes { server: usize, domain: String },
    /// List objects, structure children or the elements of one compact array.
    Data {
        server: usize,
        domain: String,
        logical_node: String,
        path: Vec<NodeComponent>,
    },
    /// List enum ordinal/label pairs for one scalar or concrete array element.
    EnumerationValues {
        server: usize,
        domain: String,
        logical_node: String,
        path: Vec<NodeComponent>,
    },
}

/// Read-only browse input with independent path and result-page limits.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowseRequest {
    /// Exact location in the immutable source graph.
    pub location: BrowseLocation,
    /// Offset within the location's native declaration order.
    pub offset: usize,
    /// Count limit checked by the service before any response allocation.
    pub limit: usize,
}

/// Bounded native type descriptor, retaining widths and exact declared identity.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrimitiveType {
    /// Declaration and observation are separate evidence origins.
    pub origin: PrimitiveOrigin,
    /// Protocol type family, not a gateway SDK coercion.
    pub name: String,
    /// Integer/float width in bits, where declared.
    pub width_bits: Option<u8>,
    /// String/octet maximum, where declared.
    pub max_length: Option<u16>,
    /// Exact MMS signed length, including variable constraints; never narrowed to u16.
    pub wire_length: Option<i32>,
    /// Actual MMS floating exponent width, where observed.
    pub exponent_width_bits: Option<u8>,
    /// Actual MMS TimeOfDay date choice, where observed.
    pub binary_time_date: Option<bool>,
}

/// A type nameplate does not replace the device's actual wire specification.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PrimitiveOrigin {
    Declared,
    Observed,
}

/// Objects, structures and native values remain different declaration roles.
#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum DataDeclaration {
    /// An object carries its declared CDC; this is not a live conformance result.
    DataObject { cdc: Option<String> },
    /// A structured DA/BDA; its children retain native order and inherited FC.
    Structure,
    /// Native primitive metadata without an inferred gateway coercion.
    Value { data_type: PrimitiveType },
    /// Enum identity remains separate from its paginated ordinal/label entries.
    Enumeration { type_id: String },
}

/// Independent observed wire projection; union child order never substitutes for it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedProjection {
    pub functional_constraint: String,
    pub array_dimensions: Vec<ArrayDimension>,
    pub structure_packed: Option<bool>,
    /// Local wire component count; complete order remains in retained source evidence.
    pub component_count: usize,
}

/// Only metadata appropriate to the actual node role is serialized.
#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum BrowseDeclaration {
    /// List cardinality and actual deletability, with unknown live properties left absent.
    DataSet { observed_deletable: Option<bool> },
    /// RCB nameplate; effective live RptID and reservation still require explicit review.
    ReportControl {
        report_kind: String,
        report_id: Option<String>,
        evidence: ReportEvidenceView,
        conf_rev: u32,
        data_set: Option<ReportDataSetView>,
    },
    /// Ordered native slot identity, without synthetic gateway point IDs.
    DataSetMember {
        member_index: usize,
        variable: NativeVariableDefinition,
    },
    /// AP name, with addresses available through the typed next location.
    AccessPoint,
    /// An exact ConnectedAP address ordinal within the selected AP.
    NetworkAddress { index: usize },
    /// One exact address parameter, including unrecognized vendor P types.
    AddressParameter { value: String },
    /// Effective MMS domain and independently optional declared ldInst.
    LogicalDevice {
        domain: String,
        declared_instance: Option<String>,
    },
    /// Exact LN name and declared class.
    LogicalNode { declared_class: Option<String> },
    /// One data declaration or concrete array element; zero is never absent.
    Data {
        /// Effective MMS domain, not reconstructed from displayed LD text.
        domain: String,
        /// Complete native path with explicit array element selections.
        path: Vec<NodeComponent>,
        /// Inherited FC; absent for data-object containers.
        functional_constraint: Option<String>,
        /// All evidenced FCs; a multi-FC scalar needs an explicit mapping choice.
        functional_constraints: Vec<String>,
        /// Actual local wire order and packing, empty when only SCL was supplied.
        projections: Vec<ObservedProjection>,
        /// Native declaration semantics, independent of SDK point categories.
        definition: DataDeclaration,
        /// Complete compact dimensions, retained for whole arrays and selected elements.
        array_dimensions: Vec<ArrayDimension>,
        /// Selected outer-to-inner indices; a prefix still denotes a subarray.
        indices: Vec<u32>,
    },
    /// A declared enum label with its exact ordinal; this is not a sample.
    EnumerationValue { ordinal: i32 },
}

/// Exact list owner, independently of the report control block's owner.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportDataSetView {
    pub domain: String,
    pub logical_node: String,
    pub name: String,
}

/// Source qualification prevents a live diagnostic from becoming an allocation claim.
#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ReportEvidenceView {
    Declared {
        template_name: String,
        instance_number: Option<u32>,
    },
    Observed {
        enabled: bool,
        reservation: Option<bool>,
        sequence_number: u16,
        general_interrogation: bool,
        purge_buffer: Option<bool>,
        entry_id_hex: Option<String>,
        time_of_entry_hex: Option<String>,
        reservation_time_seconds: Option<i16>,
        owner_hex: Option<String>,
    },
}

/// A literal component/index selector independent of SDK or protocol runtime ownership.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum NativeSelectionStep {
    Component(String),
    Index(u32),
}

/// Exact MMS object scope; association and VMD names never acquire a synthetic domain.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NativeObjectName {
    Domain { domain: String, item: String },
    Vmd { item: String },
    Association { item: String },
}

/// One ordered member's complete wire reference and access description.
#[derive(Debug, Serialize)]
pub struct NativeVariableDefinition {
    pub name: NativeObjectName,
    pub alternate_access: Option<NativeAlternateAccess>,
}

/// Access alternatives remain ordered, recursive and unexpanded.
#[derive(Debug, Serialize)]
pub struct NativeAlternateAccess {
    pub entries: Vec<NativeAccessEntry>,
}

/// Named output components are distinct from the selected input component.
#[derive(Debug, Serialize)]
pub struct NativeAccessEntry {
    pub component_name: Option<String>,
    pub selection: NativeAccessSelection,
    pub nested: Option<NativeAlternateAccess>,
}

/// Exact range cardinality and all-elements semantics survive engineering browsing.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NativeAccessSelection {
    Component { name: String },
    Index { index: u32 },
    IndexRange { low_index: u32, count: u32 },
    AllElements,
}

/// One node with a validated next location; clients never invent native references.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowseNode {
    /// Exact native name, enum label or displayed concrete array ordinal.
    pub name: String,
    /// Metadata for the actual declaration role.
    pub declaration: BrowseDeclaration,
    /// Established direct child count; unknown cardinality is not reported as zero.
    pub child_count: Option<usize>,
    /// Validated next location, absent for a leaf or an unestablished element range.
    pub target: Option<BrowseLocation>,
}

/// One bounded page, retaining its complete source identity and request location.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowsePage {
    /// Immutable original-source identity.
    pub digest: AssetDigest,
    /// Location whose child sequence this response describes.
    pub location: BrowseLocation,
    /// Total native children/elements, independent of returned page size.
    pub total: usize,
    /// Requested offset in that native sequence.
    pub offset: usize,
    /// Only the accepted bounded node page.
    pub nodes: Vec<BrowseNode>,
}

/// Explicit immutable asset and server selection; source roles are checked by the owner.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AssetSelection {
    pub digest: AssetDigest,
    pub server: usize,
}

/// Read-only comparison never accepts a caller-supplied observation or activation intent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ComparisonRequest {
    pub declaration: AssetSelection,
    pub observation: AssetSelection,
    #[serde(deserialize_with = "capture_domains")]
    pub domains: Vec<String>,
    /// Empty selects all outcomes; filtering never changes the complete fact summary.
    pub statuses: Vec<ComparisonStatus>,
    pub offset: usize,
    pub limit: usize,
}

/// Agreement describes only one fact; it never grants conformance or control authority.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ComparisonStatus {
    Agreement,
    Conflict,
    DeclaredOnly,
    ObservedOnly,
    Unknown,
}

/// Orthogonal facts retain their own conflicts and unknown evidence.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ComparisonReason {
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
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonLocation {
    pub domain: String,
    pub logical_node: Option<String>,
    pub functional_constraint: Option<String>,
    pub path: Vec<String>,
    pub member_index: Option<usize>,
}

/// Complete bounded per-fact evidence; large source directories remain browsable by digest.
#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ComparisonEvidence {
    Text {
        value: Option<String>,
    },
    Boolean {
        value: Option<bool>,
    },
    Representation {
        definition: DataDeclaration,
    },
    Dimensions {
        axes: Vec<ArrayDimension>,
    },
    DeclarationValues {
        count: Option<usize>,
    },
    Enumeration {
        type_id: String,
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
        variable: NativeVariableDefinition,
    },
    Report {
        report_kind: String,
        report_id: Option<String>,
        data_set: Option<ReportDataSetView>,
        conf_rev: u32,
        buffer_time_ms: u32,
        integrity_period_ms: u32,
        options: ComparisonReportOptions,
        triggers: ComparisonReportTriggers,
        evidence: ReportEvidenceView,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonReportOptions {
    pub sequence_number: bool,
    pub report_time_stamp: bool,
    pub reason_for_inclusion: bool,
    pub data_set_name: bool,
    pub data_reference: bool,
    pub entry_id: bool,
    pub conf_rev: bool,
    pub buffer_overflow: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonReportTriggers {
    pub data_change: bool,
    pub quality_change: bool,
    pub data_update: bool,
    pub integrity: bool,
    pub general_interrogation: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonFinding {
    pub location: ComparisonLocation,
    pub status: ComparisonStatus,
    pub reason: ComparisonReason,
    pub declaration: Option<ComparisonEvidence>,
    pub observation: Option<ComparisonEvidence>,
}

/// Counts cover all compared facts, independently of the accepted result page.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonSummary {
    pub agreement: usize,
    pub conflict: usize,
    pub declared_only: usize,
    pub observed_only: usize,
    pub unknown: usize,
}

/// Both original digests and capture provenance stay inseparable from the diagnostic.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonPage {
    pub declaration: AssetInfo,
    pub observation: AssetInfo,
    pub declaration_server: usize,
    pub observation_server: usize,
    pub domains: Vec<String>,
    pub summary: ComparisonSummary,
    pub total: usize,
    pub total_facts: usize,
    pub offset: usize,
    pub findings: Vec<ComparisonFinding>,
}

/// Exact declaration owner; a separate chosen server binds all fields to one source.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FieldTarget {
    /// Explicit FC for ambiguous observed attributes; absent only when uniquely established.
    pub functional_constraint: Option<String>,
    /// Exact effective MMS domain; declared ldInst never aliases this identity.
    pub domain: String,
    /// Exact LN name.
    pub logical_node: String,
    /// Concrete declaration path with explicit element indices.
    pub path: Vec<NodeComponent>,
}

/// Dedicated CO policy remains explicit rather than derived from a file edition or default Val.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlPolicy {
    /// Operator's expected ctlModel, checked again against the actual IED.
    pub expected_control_model: u8,
    /// Actual IEC origin category.
    pub origin_category: u8,
    /// Origin octets represented as hexadecimal.
    pub origin_identifier_hex: String,
    /// Explicit synchrocheck request.
    pub synchronism_check: bool,
    /// Explicit interlocking request.
    pub interlocking_check: bool,
    /// Explicit test request, not inferred from SCL.
    pub test: bool,
    /// Requested SBO policy, absent for direct controls.
    pub sbo_class: Option<SelectionClass>,
    /// Selection deadline where the chosen control model requires one.
    pub selection_timeout_ms: Option<u64>,
    /// Termination deadline where the chosen model requires one.
    pub termination_timeout_ms: Option<u64>,
}

/// Exact remote selection lifetime semantics.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SelectionClass {
    OperateOnce,
    OperateMany,
}

/// Point purposes cannot share an ambiguous optional-field payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum MappingPurpose {
    /// Explicit value and optional independent source quality/time.
    Read {
        value: FieldTarget,
        quality: Option<FieldTarget>,
        source_time: Option<FieldTarget>,
    },
    /// Parameter Write is distinct from CO and requires an explicit SP/SV/CF target.
    ParameterWrite { target: FieldTarget },
    /// Dedicated control target and host policy; never a passive CO read.
    Control {
        target: FieldTarget,
        policy: ControlPolicy,
    },
}

/// One requested gateway point, before any database identity is allocated.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PointMapping {
    /// Reviewed display name.
    pub name: String,
    /// Reviewed gateway key, unique in the planned device.
    pub key: String,
    /// Reviewed northward category; a file declaration does not choose telemetry.
    pub r#type: crate::enums::common::DataPointType,
    /// Reviewed display unit, never used to change the declared scalar encoding.
    pub unit: Option<String>,
    /// Explicit purpose, preserving native declaration ownership.
    pub purpose: MappingPurpose,
}

/// Report membership is selected by ordinal, so repeated references never alias.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReportPointMapping {
    /// Index in this request's points; this is not a persisted point ID.
    pub point_index: usize,
    /// Exact ordered member containing the selected logical value.
    pub value_member: usize,
    /// Exact ordered member for source quality, if configured.
    pub quality_member: Option<usize>,
    /// Exact ordered member for source time, if configured.
    pub time_member: Option<usize>,
}

/// Reservation is explicitly selected and still requires online RCB shape/ownership proof.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum ReportReservation {
    UrUnreserved,
    BrTimed { seconds: i16 },
    BrImplicitNoReservationField,
}

/// A declared RCB instance with reviewed live identity and explicit point membership.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReportMapping {
    /// Effective MMS domain of the exact RCB owner.
    pub domain: String,
    /// Exact declared LN owner.
    pub logical_node: String,
    /// Exact declared RCB instance, not its template name.
    pub report_name: String,
    /// Expected effective live RptID; a declared file RptID alone is not proof.
    pub report_id: String,
    /// Explicit reservation policy.
    pub reservation: ReportReservation,
    /// Reviewed ordinal binding of complete semantic point fields.
    pub points: Vec<ReportPointMapping>,
}

/// Compile a digest-bound selection; this does not persist or activate configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MappingRequest {
    /// Stable server position in the selected original-source graph.
    pub server: usize,
    /// Exact declared AP belonging to this server; no address is selected automatically.
    pub access_point: Option<String>,
    /// Complete point intents, checked before any result is returned.
    pub points: Vec<PointMapping>,
    /// Complete report intents; empty explicitly requests polling.
    pub reports: Vec<ReportMapping>,
}

/// Planned device identity has no invented persisted database ID.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MappedDevice {
    /// Declared ldInst when established by the source; never the runtime identity.
    pub declared_instance: Option<String>,
    /// Effective MMS domain used by the actual driver.
    pub domain: String,
}

/// Typed point intent and exact driver payload, independent of activation state.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MappedPoint {
    /// Zero-based device position in this proposal.
    pub device_index: usize,
    /// Reviewed point display name.
    pub name: String,
    /// Reviewed unique point key.
    pub key: String,
    /// Explicit attribute/telemetry destination selected by the operator.
    pub r#type: crate::enums::common::DataPointType,
    /// Reviewed display unit; native values are not rescaled.
    pub unit: Option<String>,
    /// Gateway scalar representation selected without narrowing native values.
    pub data_type: crate::enums::common::DataType,
    /// Purpose determines read versus dedicated write access.
    pub access_mode: crate::enums::common::AccessMode,
    /// Exact boot driver point JSON; no old payload form is retained.
    pub driver_config: serde_json::Value,
}

/// Report configuration retains proposal ordinals until the transaction allocates real IDs.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MappedReport {
    /// Exact RCB base variable and declared buffered kind.
    pub rcb: serde_json::Value,
    /// Driver kind, independently checked against the native declaration.
    pub kind: String,
    /// Reviewed effective RptID expectation.
    pub report_id: String,
    /// Exact declared data-set owner/reference.
    pub data_set: serde_json::Value,
    /// Declared ConfRev checked again against the actual RCB.
    pub conf_rev: u32,
    /// Explicit reservation; never inferred from the edition.
    pub reservation: ReportReservation,
    /// Ordered variable plus selector identities, including repeated members.
    pub members: Vec<serde_json::Value>,
    /// Proposal point ordinals; conversion to database IDs belongs to the commit owner.
    pub points: Vec<ReportPointMapping>,
}

/// Complete validated declaration proposal, not an applied/running model.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MappingPreview {
    /// Exact original-source digest binds every proposed reference.
    pub digest: AssetDigest,
    /// Chosen declared server owner.
    pub server: usize,
    /// Chosen declared access point.
    pub access_point: Option<String>,
    /// Every selected device, without database identities.
    pub devices: Vec<MappedDevice>,
    /// Complete reviewed point proposal.
    pub points: Vec<MappedPoint>,
    /// Complete ordered report proposal.
    pub reports: Vec<MappedReport>,
}

/// Host admission moves from the page through serialization to the last body clone.
/// This port exposes no executor, semaphore or storage implementation to callers.
pub trait EngineeringBodyReservation: Send + Sync {
    /// Conservative body bound owned by this exact response.
    fn capacity(&self) -> usize;
    /// Validate the encoded length and retain its actual bytes through transport ownership.
    fn into_body(self: Box<Self>, bytes: OutputBuffer) -> NGResult<Bytes>;
}

/// A bounded page keeps its response admission even after the service worker finishes.
pub struct EngineeringOutput<T> {
    /// The selected declaration metadata, without transport envelopes.
    pub page: T,
    /// Host-owned admission cannot be separated from consuming this output.
    reservation: Box<dyn EngineeringBodyReservation>,
}

impl<T: Serialize> Serialize for EngineeringOutput<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // The owning admission remains live while the complete payload is counted or encoded.
        self.page.serialize(serializer)
    }
}

impl<T> EngineeringOutput<T> {
    /// The host attaches real admission before returning a page to its caller.
    pub fn new(page: T, reservation: Box<dyn EngineeringBodyReservation>) -> Self {
        Self { page, reservation }
    }

    /// Transform an admitted response without detaching its byte ownership.
    pub fn map<U>(self, transform: impl FnOnce(T) -> U) -> EngineeringOutput<U> {
        EngineeringOutput {
            page: transform(self.page),
            reservation: self.reservation,
        }
    }

    /// Count the complete transport envelope before allocating original-domain output backing.
    pub fn encode_json<S: Serialize>(&self, value: &S) -> NGResult<OutputBuffer> {
        let mut counter = EncodedLength {
            used: 0,
            remaining: self.reservation.capacity(),
        };
        serde_json::to_writer(&mut counter, value)
            .map_err(|_| EngineeringError::Capacity("encoded engineering response bytes"))?;
        let owner = Output::current()
            .map_err(|error| EngineeringError::io("original engineering output owner", error))?;
        let mut bytes = OutputBuffer::new(owner)
            .map_err(|_| EngineeringError::Capacity("encoded engineering response allocation"))?;
        serde_json::to_writer(&mut bytes, value).map_err(|error| match error.io_error_kind() {
            Some(io::ErrorKind::OutOfMemory | io::ErrorKind::WouldBlock) => NGError::from(
                EngineeringError::Capacity("encoded engineering response allocation"),
            ),
            Some(io::ErrorKind::TimedOut) => NGError::from(EngineeringError::Deadline),
            _ => NGError::from(error),
        })?;
        Ok(bytes)
    }

    /// Drop the intermediate DTO and transfer admission into the encoded response owner.
    pub fn into_body(self, bytes: OutputBuffer) -> NGResult<Bytes> {
        let Self { page, reservation } = self;
        drop(page);
        reservation.into_body(bytes)
    }
}

/// Serialize only inside the final request responder's original output scope.
impl<T: Serialize> Responder for EngineeringOutput<T> {
    type Body = BoxBody;
    fn respond_to(self, _: &HttpRequest) -> HttpResponse<Self::Body> {
        let encoded = self.encode_json(&WebResponse::ok(&self.page));
        let bytes = match encoded {
            Ok(bytes) => bytes,
            Err(error) => return actix_web::ResponseError::error_response(&WebError::from(error)),
        };
        let owner = bytes.owner().clone();
        match self.into_body(bytes) {
            Ok(bytes) => {
                let mut response = HttpResponse::Ok()
                    .insert_header(("Cache-Control", "no-store"))
                    .content_type("application/json")
                    .body(bytes);
                response.head_mut().output_owner = Some(owner);
                response
            }
            Err(error) => {
                if let Err(error) = owner.check_output() {
                    output_failure(error)
                } else {
                    actix_web::ResponseError::error_response(&WebError::from(error))
                }
            }
        }
    }
}

struct EncodedLength {
    used: usize,
    remaining: usize,
}
impl Write for EncodedLength {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other("engineering body byte admission exceeded"))?;
        self.used += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Operator selects exact domains and the installed configuration before live capture.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CaptureRequest {
    pub channel_id: i32,
    pub configuration_revision: crate::domain::configuration::ConfigurationRevision,
    #[serde(deserialize_with = "capture_domains")]
    pub domains: Vec<String>,
}

fn capture_domains<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    struct Domains;
    impl<'de> serde::de::Visitor<'de> for Domains {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("one to 256 exact MMS domains")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut sequence: A,
        ) -> Result<Self::Value, A::Error> {
            let mut values = Vec::new();
            while let Some(value) = sequence.next_element::<String>()? {
                if values.len() == 256
                    || value.is_empty()
                    || value.len() > 255
                    || !value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    return Err(A::Error::custom(
                        "capture domains exceed their native count or name bound",
                    ));
                }
                values.try_reserve(1).map_err(A::Error::custom)?;
                values.push(value);
            }
            if values.is_empty() {
                return Err(A::Error::custom("capture domains are empty"));
            }
            Ok(values)
        }
    }
    deserializer.deserialize_seq(Domains)
}

/// Host-owned offline engineering interface; no dynamic-driver connection dependency.
#[async_trait]
pub trait Engineering: Send + Sync + 'static {
    /// Report actual ingestion availability and its admission limits.
    fn status(&self) -> EngineeringStatus;
    /// Observe one transport upload rejected by the installed per-file byte limit.
    fn record_original_file_limit_refusal(&self);
    /// Capture actual registered observations and persist their complete immutable source.
    async fn capture_mms(
        &self,
        request: RequestInput<CaptureRequest>,
        principal: crate::authentication::AuthenticatedPrincipal,
        deadline: std::time::Instant,
    ) -> RequestInput<NGResult<AssetInfo>>;
    /// Validate complete source bytes, persist them, then return committed metadata.
    async fn import_scl(
        &self,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<AssetInfo>;
    /// Validate original NSD with its pinned schema, then persist exact namespace facts.
    async fn import_nsd(
        &self,
        role: NsdRole,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<AssetInfo>;
    /// Persist opaque supporting bytes; this operation never interprets or activates a model.
    async fn import_document(
        &self,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<AssetInfo>;
    /// Read committed source metadata without compiling document bytes.
    async fn asset_info(&self, digest: AssetDigest) -> NGResult<AssetInfo>;
    /// Read one immutable asset's bounded server-selection page.
    async fn preview(
        &self,
        digest: AssetDigest,
        offset: usize,
        limit: usize,
    ) -> NGResult<EngineeringOutput<AssetPreview>>;
    /// Browse one digest-bound page without any live driver or IO during traversal.
    async fn browse(
        &self,
        digest: AssetDigest,
        request: RequestInput<BrowseRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<BrowsePage>>>;
    /// Compare explicit declaration/observation roles without driver IO or activation.
    async fn compare(
        &self,
        request: RequestInput<ComparisonRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<ComparisonPage>>>;
    /// Preflight one exact GOOSE source from immutable SCL and captured MMS evidence.
    async fn plan_goose_source(
        &self,
        request: RequestInput<super::engineering_goose::SourceRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<super::engineering_goose::SourcePlan>>>;
    /// Compile an entire digest-bound proposal, without publication or driver IO.
    async fn compile_mapping(
        &self,
        digest: AssetDigest,
        request: RequestInput<MappingRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<MappingPreview>>>;
    /// Retrieve original bytes after a digest and durable-reference integrity check.
    async fn original(&self, digest: AssetDigest) -> NGResult<EngineeringOriginal>;
}
