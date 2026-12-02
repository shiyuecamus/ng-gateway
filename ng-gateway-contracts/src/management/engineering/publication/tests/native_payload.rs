//! Schema forms for the SDK and native source payloads embedded in a management publication.

use crate::management::channel::Sha256Digest;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(transparent)]
pub(super) struct NativeDigest(#[schemars(with = "Sha256Digest")] String);

#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AssetSelection {
    pub digest: NativeDigest,
    pub server: usize,
}

/// A part-specific declaration cannot become a global device edition or runtime grant.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(super) enum StandardPart {
    /// Configuration description syntax and engineering files.
    Scl6,
    /// Namespace hierarchy, modelling principles and conceptual applicability.
    Semantics71,
    /// Abstract communication service semantics.
    Acsi72,
    /// Common data-class namespace.
    DataClasses73,
    /// Logical-node/data-object namespace.
    LogicalNodes74,
    /// MMS and Ethernet service mappings, including GOOSE.
    Mapping81,
}

/// Exact edition coordinates avoid floating-point and SCL-to-MMS inference.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Edition {
    /// Positive standard edition number.
    pub major: u16,
    /// Amendment coordinate, independent of a schema release.
    pub amendment: u16,
}

/// The role is attached by the operator, not inferred from arbitrary document bytes.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(super) enum DocumentRole {
    /// Protocol implementation conformance statement.
    Pics,
    /// Protocol implementation extra information for testing.
    Pixit,
    /// Model implementation conformance statement, including private extensions.
    Mics,
    /// Technical issue implementation conformance statement.
    Tics,
    /// Device/vendor model, firmware or application documentation.
    VendorDocumentation,
    /// Applicable standards or namespace material, with its own provenance.
    StandardReference,
}

/// A declaration cites an existing immutable asset without changing its source role.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct DocumentReference {
    /// Original-byte SHA-256 identifier.
    pub digest: NativeDigest,
    /// Explicit documentary purpose within this IED contract.
    pub roles: Vec<DocumentRole>,
    /// Operator label, never used as a filesystem path.
    pub label: String,
    /// Optional bounded page/clause locator; it is not machine verification.
    pub locator: Option<String>,
}

/// Vendor-declared applicability remains separate from observations and field validation.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct PartDeclaration {
    /// The exact IEC 61850 part owning this declaration.
    pub part: StandardPart,
    /// Declared edition/amendment, with no implied capability authorization.
    pub edition: Edition,
    /// Exact cited publication identification.
    pub publication: String,
    /// References into this contract's document list, by source digest.
    pub sources: Vec<NativeDigest>,
}

/// Exact documentary support is never an observed capability or a runtime authorization.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(super) enum SupportDeclaration {
    /// The cited original explicitly claims support in the selected object scope.
    Supported,
    /// The cited original explicitly claims no support in the selected object scope.
    Unsupported,
}

/// One exact DO/SDO component preserves anonymous array indices without path aliases.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ObjectComponent {
    /// Exact original object name; dots or dollar signs are not interpreted as separators.
    pub name: String,
    /// Empty selects the whole declaration; supplied indices select exact anonymous axes.
    #[schemars(length(max = 64))]
    pub indices: Vec<u32>,
}

/// A PICS statement refers to an exact declared or explicitly indexed object scope.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ObjectScope {
    /// Exact captured MMS logical-device domain.
    pub domain: String,
    /// Exact LN instance within that domain.
    pub logical_node: String,
    /// Complete DO/SDO path, excluding the primitive service attributes.
    pub path: Vec<ObjectComponent>,
}

/// Substitution presence can use only an exact cited PICS original and object scope.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SubstitutionDeclaration {
    /// Object-specific support statement; it is not a client-supplied certification flag.
    pub support: SupportDeclaration,
    /// Exact same-contract PICS original digest, retained through association capture.
    pub source: NativeDigest,
    /// Bounded original clause/page/table locator supporting this particular assertion.
    pub locator: String,
    /// Exact objects to which the cited assertion applies; no wildcard scope exists.
    pub objects: Vec<ObjectScope>,
}

/// One association's complete declaration set; empty parts means unknown, never Ed1.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct IedContract {
    /// Optional declared manufacturer; absent is explicitly unknown.
    pub manufacturer: Option<String>,
    /// Optional declared device model.
    pub model: Option<String>,
    /// Optional declared firmware identifier, not an observed identity proof.
    pub firmware: Option<String>,
    /// Exact LD bindings owned by the published association.
    pub domains: Vec<String>,
    /// Immutable source references and operator-supplied documentary roles.
    pub documents: Vec<DocumentReference>,
    /// Independently declared parts; no global edition field exists.
    pub parts: Vec<PartDeclaration>,
    /// Explicit documentary substitution statements; an empty list means unknown support.
    pub substitution: Vec<SubstitutionDeclaration>,
}

/// Explicit original namespace basis; empty selection grants no namespace qualification.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct NamespaceBasis {
    /// Explicit inspected declaration rules; this is separate from every device publication edition.
    pub rules: NamespaceRules,
    /// Independently selected inspected presence publication; omission is never defaulted.
    pub presence_rules: PresenceRules,
    /// Exact immutable data namespace originals; no latest-release or role sniffing exists.
    pub data: Vec<NativeDigest>,
    /// Exact service/applicability/data combinations, never all available service candidates.
    pub services: Vec<NamespaceService>,
}

/// Original publication basis for declaration-only namespace and presence assessment.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(super) enum NamespaceRules {
    /// IEC 61850-7-1:2011 clauses 13.3 and 13.4, independently of presence conditions.
    Iec71Edition2,
}

/// Inspected condition publications do not claim complete device or standard qualification.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(super) enum PresenceRules {
    /// Informative IEC TR 61850-90-10:2017 Annex B Table B.1.
    Tr9010Edition1,
    /// Inspected IEC 61850-7-1:2011/AMD1:2020 conditions and the published Part 7-2 MO rule.
    Iec71Amendment2020,
}

/// Original mapping profile facts are independent of native capability and source edition.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(super) enum MappingPrimitive {
    /// Six-octet L2 destination address representation.
    Octet6,
    /// Sixteen-octet explicitly selected IP address representation.
    Octet16,
}

/// One explicitly selected service mapping retains its own original applicability file.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct NamespaceService {
    /// Actual immutable ServiceNS original digest.
    pub service: NativeDigest,
    /// Actual immutable ApplicableServiceNS original digest.
    pub applicability: NativeDigest,
    /// Exact selected data original whose import chain supplies ACSI definitions.
    pub data: NativeDigest,
    /// Explicit mapping representations, not inferred from a SCL bType or namespace filename.
    pub primitives: Vec<MappingPrimitive>,
}

/// Exact declaration/observation and network selections; no first-match defaults exist.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SourceSelection {
    /// Explicit namespace basis is required on the wire; no legacy/default request shape remains.
    pub namespaces: NamespaceBasis,
    /// Immutable SCL graph and its explicit server ordinal.
    pub declaration: AssetSelection,
    /// Host-captured MMS graph and its explicit server ordinal.
    pub observation: AssetSelection,
    /// Actual effective MMS domain, never an inferred IED/LD concatenation.
    pub domain: String,
    /// Exact GSEControl name in this domain's LLN0.
    pub control: String,
    /// Selected declared access point, including a resolved ServerAt relationship.
    pub access_point: String,
    /// Selected subnetwork containing this exact control's GSE entry.
    pub subnetwork: String,
}
