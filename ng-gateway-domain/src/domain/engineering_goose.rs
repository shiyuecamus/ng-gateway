//! Digest-bound GOOSE source preflight; these diagnostics grant no runtime authority.

use super::{
    engineering::{
        ArrayDimension, AssetInfo, AssetSelection, ComparisonStatus, DataDeclaration,
        NativeVariableDefinition, PrimitiveType,
    },
    ied_contract::CapturedDeclarations,
};
use crate::domain::engineering::ArrayDimension as EngineeringArrayDimension;
use ng_gateway_sdk::engineering::{
    declarations::{Edition, SupportDeclaration},
    namespaces::NamespaceBasis,
    AssetDigest,
};
use serde::{Deserialize, Serialize};

/// Source-bound declaration qualification diagnostics do not certify actual device namespaces.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceEvidence {
    /// The exact capture-time part declaration's relation to the explicitly selected rules.
    pub profile_applicability: NamespaceProfileApplicability,
    /// Independently captured part7-2 applicability for the selected condition publication.
    pub presence_applicability: NamespaceProfileApplicability,
    /// Every admitted original whose immutable digest/role participates in compilation.
    pub originals: Vec<AssetInfo>,
    /// Full selected-domain logical-node declarations, in original SCL order.
    pub logical_nodes: Vec<NamespaceLogicalNode>,
    /// Complete actual FC-root types, including fields outside the selected GOOSE data set.
    pub actual_types: Vec<SourceTypeScope>,
    /// Actual IED namespace/service/profile/native qualification remains a separate gate.
    pub runtime_qualified: bool,
}

/// One precise complete FCD relationship preserves missing and extra source roots.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceTypeScope {
    /// Exact logical-node instance name.
    pub logical_node: String,
    /// Complete top-level FCD object root.
    pub object: String,
    /// Exact FC token, retained independently from other FCD projections.
    pub functional_constraint: String,
    /// Every compact primitive/cardinality/sibling relationship remains visible.
    pub relationship: TypeRelationship,
}

/// A compatible operator declaration permits assessment rules, never a device/runtime certificate.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum NamespaceProfileApplicability {
    /// No same-revision documentary snapshot exists.
    Unrecorded,
    /// The selected LD is outside the captured association's explicit documentary scope.
    DomainNotDeclared,
    /// This snapshot has no independently declared part7-1.
    PartNotDeclared,
    /// The selected rule implementation has not qualified this exact edition/amendment.
    UnqualifiedEdition { edition: Edition },
    /// Captured part7-1 declaration aligns with the selected assessed publication rules.
    DeclaredForRules { edition: Edition },
}

/// Full LN declaration/type results retain known conflicts and unknown facts separately.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceLogicalNode {
    /// Exact effective domain and actual declared LN identity.
    pub domain: String,
    /// Exact declared logical-node instance name.
    pub logical_node: String,
    /// Every declared top-level object was covered, including mandatory/group obligations.
    pub object_count: usize,
    /// Every actual DO in original order with four independently traceable namespace owners.
    pub objects: Vec<NamespaceObject>,
    /// An established declaration/original relationship conflicts.
    pub conflict: bool,
    /// Unestablished namespaces, type parameters or context still require evidence.
    pub unresolved: bool,
}

/// Complete top-level declaration evidence, separate from device runtime qualification.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceObject {
    /// Exact actual declared object name; no numbered-name alias is generated.
    pub name: String,
    /// Original LLN0 base namespace result.
    pub logical_device: NamespaceState,
    /// Original effective LN namespace result.
    pub logical_node: NamespaceState,
    /// Original effective DATA namespace result.
    pub data: NamespaceState,
    /// Independent CDC namespace or exact original definition owner.
    pub cdc: NamespaceState,
    /// Complete compact templates and exact DAI prefixes; array cardinalities are not expanded.
    pub scopes: Vec<NamespaceScope>,
    /// Actual generation-bound MMS reads, distinct from declaration qualification.
    pub observations: NamespaceObservations,
    /// Known full CDC/type/presence conflicts for this object.
    pub conflict: bool,
    /// Unknown namespace/class/CDC/type/context facts for this object.
    pub unresolved: bool,
}

/// One exact namespace scope keeps object hierarchy, axes and default applicability independent.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceScope {
    /// Full named DO/SDO hierarchy with independent declared axis evidence.
    pub path: Vec<NamespacePathPart>,
    /// Original uniform default applicability or complete concrete indices.
    pub position: NamespacePosition,
    /// All original declared values and independent value-kind provenance.
    pub declarations: NamespaceDeclarations,
    /// Exact namespace read witnesses for this position; templates do not choose an index.
    pub observations: NamespaceObservations,
    /// Exact CDC presence for this template or concrete DAI namespace scope.
    pub presence: NamespacePresence,
    /// Cited PICS assertion and separate actual SV evidence, never a certification token.
    pub substitution: NamespaceSubstitution,
    /// Declared control mode remains separate from captured CF value and service authority.
    pub control_model: NamespaceControlModel,
    /// Actual LD base declaration and original owner.
    pub logical_device: NamespaceState,
    /// Actual effective LN declaration and original owner.
    pub logical_node: NamespaceState,
    /// Actual effective DATA namespace, without a guessed nested default.
    pub data: NamespaceState,
    /// Independent CDC original namespace or definition owner.
    pub cdc: NamespaceState,
    /// Established namespace/type/presence conflict for this source scope.
    pub conflict: bool,
    /// Unproven namespace/type/presence/bounds evidence for this scope.
    pub unresolved: bool,
}

/// One exact control-mode declaration preserves independent raw capture qualification.
#[derive(Debug, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NamespaceControlModel {
    /// The complete original CDC contains no control-mode declaration.
    NotApplicable,
    /// Exact declared mode or original owner is not established.
    Unknown,
    /// Exact semantic label and independent captured value state.
    Declared {
        /// Standard CtlModelKind label, never a local EnumType ID.
        value: String,
        /// Separate CF observation state, without copying declaration defaults.
        observation: NamespaceControlModelObservation,
        /// Actual value/type contradicts the exact declared mode.
        conflict: bool,
    },
}

/// Raw CF read failures and missing context remain distinct from invalid values.
#[derive(Debug, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NamespaceControlModelObservation {
    /// Directory, exact scope or successful read evidence is absent.
    Unestablished,
    /// The exact captured CF read returned a remote access failure.
    ReadFailure,
    /// Exact original enum label decoded from the captured integer ordinal.
    Value { value: String },
    /// Captured primitive width or enum ordinal is invalid.
    Invalid,
}

/// Documentary support is distinct from complete captured SV type/directory evidence.
#[derive(Debug, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NamespaceSubstitution {
    /// No source/scope or complete actual evidence was established.
    Unknown,
    /// One exact cited assertion was inspected alongside closed observed object evidence.
    Declared {
        /// Immutable PICS assertion original digest.
        source: AssetDigest,
        /// Exact clause/page/table locator of this assertion.
        locator: String,
        /// Explicit original support statement, never an observed grant.
        support: SupportDeclaration,
        /// Whether the complete captured object has an SV projection.
        observed_sv: bool,
    },
}

/// Contextual presence retains its original violation owner instead of a synthetic permission.
#[derive(Debug, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NamespacePresence {
    /// Complete assessed constraints are satisfied.
    Satisfied,
    /// Missing original or contextual evidence remains unproven.
    Unknown,
    /// A known violation cites the exact NSD member owning its requirement.
    Violated {
        digest: AssetDigest,
        member: String,
        source_offset: usize,
        reason: NamespacePresenceViolation,
    },
}

/// Complete-presence violation causes remain distinct on the host wire boundary.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NamespacePresenceViolation {
    Missing,
    Cardinality,
    Forbidden,
    Numbering,
    Group,
}

/// Unselected setting groups and empty declarations remain independently inspectable.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceDeclarations {
    /// Original LLN0 declaration values.
    pub logical_device: NamespaceAttributeDeclaration,
    /// Original selected LN declaration values.
    pub logical_node: NamespaceAttributeDeclaration,
    /// Original exact DO/SDO declaration values.
    pub data: NamespaceAttributeDeclaration,
    /// Original exact CDC namespace declaration values.
    pub cdc: NamespaceAttributeDeclaration,
}

/// Every state belongs to the separately pinned MMS observation asset in SourcePlan.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceObservations {
    pub logical_device: NamespaceObservedState,
    pub logical_node: NamespaceObservedState,
    pub data: NamespaceObservedState,
    pub cdc: NamespaceObservedState,
}

impl NamespaceObservations {
    /// Established lexical/reference conflicts remain visible even alongside missing evidence.
    pub fn has_conflict(&self) -> bool {
        [
            &self.logical_device,
            &self.logical_node,
            &self.data,
            &self.cdc,
        ]
        .into_iter()
        .any(|field| {
            matches!(
                field.namespace_reference,
                NamespaceObservedReference::Conflict { .. }
            ) || matches!(
                field.declaration_comparison,
                NamespaceObservedComparison::Conflict
            ) || matches!(
                field.effective_namespace,
                NamespaceEffectiveState::Conflict { .. }
            )
        })
    }

    /// Any missing independent binding/comparison operand keeps the joined source unqualified.
    pub fn has_unknown(&self) -> bool {
        [
            &self.logical_device,
            &self.logical_node,
            &self.data,
            &self.cdc,
        ]
        .into_iter()
        .any(|field| {
            matches!(
                field.namespace_reference,
                NamespaceObservedReference::Unknown { .. }
            ) || matches!(
                field.declaration_comparison,
                NamespaceObservedComparison::Unknown { .. }
            ) || matches!(
                field.effective_namespace,
                NamespaceEffectiveState::Unknown { .. }
            )
        })
    }
}

/// Actual coverage, FCD read, selection and raw value are independently inspectable source facts.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceObservedState {
    /// Explicit or inherited effective owner under captured applicable rules; no runtime grant.
    pub effective_namespace: NamespaceEffectiveState,
    /// Binding of this actual selected native value to one exact admitted NSD data original.
    pub namespace_reference: NamespaceObservedReference,
    /// Original lexical declaration comparison; inherited/grouped values are never manufactured.
    pub declaration_comparison: NamespaceObservedComparison,
    pub type_evidence: NamespaceTypeEvidence,
    pub read_evidence: NamespaceReadEvidence,
    pub selection: NamespaceSelectionEvidence,
    pub value: Option<NamespaceReadValue>,
}

/// Effective ownership preserves native and definition evidence as distinct provenance.
#[derive(Debug, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NamespaceEffectiveState {
    Known {
        digest: AssetDigest,
        origin: NamespaceEffectiveOrigin,
    },
    Unknown {
        reason: NamespaceEffectiveUnknown,
    },
    Conflict {
        reason: NamespaceObservedConflict,
    },
}

/// A definition default retains both its resolved owner and the actual namespace context.
#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NamespaceEffectiveOrigin {
    Observed {
        level: NamespaceLevel,
    },
    Hierarchy {
        level: NamespaceLevel,
    },
    Definition {
        namespace_digest: AssetDigest,
        observed_level: NamespaceLevel,
    },
}

/// Missing applicability and unavailable source facts require different operator evidence.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NamespaceEffectiveUnknown {
    Binding { reason: NamespaceObservedUnknown },
    ProfileUnestablished,
    ParentUnestablished,
    CdcDefinitionUnestablished,
}

/// Actual original binding is independent of read/type/selection/raw evidence.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum NamespaceObservedReference {
    Matched { digest: AssetDigest },
    Unknown { reason: NamespaceObservedUnknown },
    Conflict { reason: NamespaceObservedConflict },
}

/// The missing actual operand remains precise and cannot establish an inheritance rule.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NamespaceObservedUnknown {
    TypeUnobserved,
    ScopeAbsent,
    AttributeAbsent,
    FunctionalConstraintAbsent,
    ReadUnobserved,
    ReadFailure,
    SelectionUnavailable,
    SelectionRequired,
    MissingValue,
    UnspecifiedRevision,
    MissingOriginal,
}

/// Representation, syntax and exact original-purpose conflicts have separate remedies.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NamespaceObservedConflict {
    PrimitiveRepresentation,
    AttributeArray,
    SelectionInvalid,
    ValueRepresentation,
    NamespaceSyntax,
    OriginalPurpose,
}

/// A lexical comparison never substitutes for an NSD binding or runtime qualification.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum NamespaceObservedComparison {
    Agreement,
    Conflict,
    Unknown { reason: NamespaceComparisonUnknown },
}

/// A declaration-only absence/group/default is different from an unproven actual value.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NamespaceComparisonUnknown {
    ActualValueUnproven,
    DeclarationAbsent,
    DeclarationUnobserved,
    DeclarationUnspecified,
    SettingGroup,
}

/// Complete actual EX type coverage never grants namespace inheritance or profile permission.
#[derive(Debug, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NamespaceTypeEvidence {
    Unobserved,
    ScopeAbsent,
    AttributeAbsent,
    FunctionalConstraintAbsent,
    Present {
        definition: DataDeclaration,
        dimensions: Vec<ArrayDimension>,
        structure_packed: Option<bool>,
    },
}

/// This is the complete FCD Read outcome, not proof that a namespace field or value exists.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum NamespaceReadEvidence {
    Unobserved,
    Success,
    Failure { code: String },
}

/// Concrete actual bounds and compact template positions remain distinct.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NamespaceSelectionEvidence {
    Unavailable,
    Concrete,
    Required,
    Invalid,
}

/// Exact selected native Data survives a metadata representation conflict; integers remain strings.
#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NamespaceReadValue {
    Array { values: Vec<NamespaceReadValue> },
    Structure { values: Vec<NamespaceReadValue> },
    Boolean { value: bool },
    Integer { value: String },
    Unsigned { value: String },
    Binary32 { hex: String },
    Binary64 { hex: String },
    BitString { hex: String, unused_bits: u8 },
    BooleanArray { hex: String, unused_bits: u8 },
    OctetString { hex: String },
    VisibleString { value: String },
    MmsString { value: String },
    BinaryTime { hex: String },
    UtcTime { hex: String },
    ObjectIdentifier { hex: String },
}

/// Declaration metadata does not identify an active setting group or authorize a write.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceAttributeDeclaration {
    /// Missing, unread, empty, grouped and unique declarations are different source facts.
    pub resolution: NamespaceResolution,
    /// Exact original template or concrete DAI value owner when one was established.
    pub origin: Option<NamespaceOrigin>,
    /// Independently effective SCL valKind, separate from value origin and runtime permissions.
    pub value_kind: Option<String>,
    /// Every original value and setting-group identity, without selecting or deduplicating values.
    pub values: Vec<NamespaceDeclaredValue>,
}

/// One unmodified original source value with its independent optional setting-group identity.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceDeclaredValue {
    /// Exact original lexical text.
    pub lexical: String,
    /// Explicit source setting group, absent for an ungrouped value.
    pub setting_group: Option<u32>,
}

/// Declaration completeness remains distinct from namespace pin matching.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NamespaceResolution {
    /// The complete declaration has no such attribute.
    Absent,
    /// Type evidence has not observed declaration values.
    Unobserved,
    /// The attribute exists without an established value.
    Unspecified,
    /// Original values require explicit setting-group qualification.
    SettingGroupRequired,
    /// Exactly one ungrouped source value exists.
    Unique,
}

/// Names and declared axis evidence never flatten into an ambiguous indexed string.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespacePathPart {
    /// Exact original object name, independently of every array index.
    pub name: String,
    /// Compact cardinality, packing and symbolic count provenance.
    pub dimensions: Vec<EngineeringArrayDimension>,
}

/// Template scope and a concrete source position are different kinds of evidence.
#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NamespacePosition {
    /// Source default coverage, independently of the number of returned diagnostic rows.
    Template {
        /// Decimal string preserves cardinalities exceeding JavaScript's exact integer range.
        remaining_instances: Option<String>,
    },
    /// One exact source DAI prefix, preserving every named level and independent index axis.
    Instance {
        /// Outer-to-inner indices for each corresponding named path component.
        indices: Vec<Vec<u32>>,
        /// All declared index bounds were established; this is not runtime authorization.
        bounds_known: bool,
    },
}

/// Declared value provenance survives namespace inheritance.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceValue {
    /// Exact unmodified original value.
    pub lexical: String,
    /// Template default or concrete DAI value owner.
    pub origin: NamespaceOrigin,
    /// Actual owner level, independently of the evaluated target level.
    pub level: NamespaceLevel,
}

/// Actual declaration owner, never a runtime namespace read.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NamespaceOrigin {
    Template,
    Instance,
}

/// Four independent semantic levels retained across inheritance.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NamespaceLevel {
    LogicalDevice,
    LogicalNode,
    Data,
    Cdc,
}

/// One exact original value/result cannot be replaced with an inferred namespace default.
#[derive(Debug, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NamespaceState {
    /// Exact value and pinned original namespace component agree.
    Matched {
        digest: AssetDigest,
        value: NamespaceValue,
    },
    /// The actual imported definition establishes this namespace owner.
    Definition {
        digest: AssetDigest,
        name: String,
        source_offset: usize,
    },
    /// Unestablished facts retain both their reason and any actual declared value.
    Unknown {
        reason: NamespaceUnknown,
        value: Option<NamespaceValue>,
    },
}

/// Missing declarations, missing originals and unread values require different evidence.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NamespaceUnknown {
    MissingBase,
    UnspecifiedValue,
    Unobserved,
    SettingGroup,
    UnspecifiedRevision,
    MissingOriginal,
    MissingType,
    MissingDefinition,
}

/// Exact declaration/observation and network selections; no first-match defaults exist.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SourceRequest {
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

/// Complete wire type; every sibling, anonymous axis and ordered component survives.
#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum MemberType {
    /// Fixed cardinality; element descriptions remain compact and are never unrolled.
    Array {
        count: usize,
        element: Box<MemberType>,
    },
    /// Named or anonymous wire components retain their original positions.
    Structure { components: Vec<TypeComponent> },
    /// Exact actual scalar constraints; SCL primitives never substitute for observations.
    Primitive { specification: PrimitiveType },
}

/// One original structure slot, including any anonymous component.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TypeComponent {
    /// Absent stays anonymous, rather than being replaced by a synthetic label.
    pub name: Option<String>,
    /// Complete recursively observed wire type.
    pub value_type: MemberType,
}

/// One exact data-set position; repeated variables remain distinct entries.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Member {
    /// Zero-based original data-set slot.
    pub member_index: usize,
    /// Complete native variable identity and access tree.
    pub variable: NativeVariableDefinition,
    /// Complete type selected by this exact variable/access definition.
    pub value_type: MemberType,
    /// Complete selected abstract relationship; it grants no mapping/profile authority.
    pub type_relationship: TypeRelationship,
}

/// Array cardinality and abstract field representations remain separate from wire layout.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TypeRelationship {
    /// Exact inspected relationship, including explicit missing/extra/conflicting complete roots.
    pub status: ComparisonStatus,
    /// Compact inspected facts, never an expanded element count.
    pub checked: usize,
    /// Facts not established by these declaration and observation models.
    pub unknown: usize,
}

/// Original SCL P-type/value; no profile-less Ethernet interpretation is inferred.
#[derive(Debug, Serialize)]
pub struct AddressParameter {
    /// Exact SCL address type.
    pub kind: String,
    /// Exact original declared text, including unknown vendor parameters.
    pub value: String,
}

/// Parsed explicit communication values, separate from native frame identity and activation.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Network {
    /// Configured multicast destination only; the actual publisher source remains unestablished.
    pub destination: Option<[u8; 6]>,
    /// Explicit Ethernet APPID, with no edition/default or GoID inference.
    pub app_id: Option<u16>,
    /// Explicit VID including zero; this field does not infer tag presence.
    pub vlan_id: Option<u16>,
    /// Explicit PCP, independent of header/member simulation/test flags.
    pub vlan_priority: Option<u8>,
}

/// Declared security is preserved; signed traffic cannot silently become ordinary GOOSE.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Security {
    /// Explicit original unsigned declaration.
    None,
    /// Original signature requirement.
    Signature,
    /// Original signature and encryption requirement.
    SignatureAndEncryption,
}

/// Independent unresolved authority gates, separate from completed member/type preflight.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Requirement {
    /// One or more selected abstract type facts remain unproven.
    DeclaredTypeRelationship,
    /// Applicable ACSI/mapping parts and subscriber timing/recovery policy.
    ProfileAndEdition,
    /// Actual namespace and required service evidence for this publisher.
    NamespaceAndServices,
    /// Explicit normal/test/simulation domain and its operator authority.
    SimulationDomain,
    /// Qualified physical source/interface and original-arrival clock policy.
    NativeIdentityAndClock,
    /// Declared security and the supported ordinary unsigned stream policy.
    SecurityPolicy,
    /// Complete point projection, retained catalog ownership and atomic publication.
    RuntimePublication,
}

/// Documentary association scope is distinct from observed services and runtime permissions.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CapturedDomainApplicability {
    /// No same-revision claims were recorded; no scope is inferred.
    Unrecorded,
    /// The exact selected MMS domain occurs in the captured association contract.
    Declared,
    /// The captured contract does not declare the selected domain; the conflict stays explicit.
    NotDeclared,
}

/// Complete two-source preflight result; immutable evidence is distinct from activation.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcePlan {
    /// Complete capture-time declarations; later configuration changes cannot replace this owner.
    pub captured_declarations: CapturedDeclarations,
    /// Exact selected-domain applicability, granting no profile or runtime qualification.
    pub captured_domain_applicability: CapturedDomainApplicability,
    /// Explicit pinned NSD declaration evidence; never equivalent to runtime admission.
    pub namespaces: NamespaceEvidence,
    /// Committed declaration metadata and original-byte digest.
    pub declaration: AssetInfo,
    /// Committed observation metadata, including captured channel/revision/association.
    pub observation: AssetInfo,
    /// Exact server/network selection, echoed only after successful compilation.
    pub selection: SourceRequest,
    /// Original bound data-set name owned by the selected LLN0.
    pub data_set: String,
    /// Original GSEControl appID text, distinct from Ethernet APPID.
    pub goose_id: String,
    /// Nonzero declared revision; no live confirmation is implied.
    pub configuration_revision: u32,
    /// Absence stays unknown, rather than meaning authenticated or unsigned.
    pub security: Option<Security>,
    /// Optional original fixed-offset declaration.
    pub fixed_offsets: Option<bool>,
    /// Complete original selected network parameters.
    pub address_parameters: Vec<AddressParameter>,
    /// Shared source-compiler communication values retain absent original fields.
    pub network: Network,
    /// Exact decimal publisher timing, independent of subscriber TAL policy.
    pub minimum_time_ms: Option<String>,
    /// Exact decimal publisher maximum timing, with no inferred default.
    pub maximum_time_ms: Option<String>,
    /// Every complete ordered member, including repeats and array selections.
    pub members: Vec<Member>,
    /// Separate authority/publication gates remain open after preflight.
    pub unresolved_requirements: Vec<Requirement>,
}

#[cfg(test)]
mod namespace_contract_tests {
    use super::SourceRequest;
    use std::error::Error as StdError;

    /// Namespace selections are explicit and unknown fields cannot substitute a legacy contract.
    #[test]
    fn original_basis_is_required_on_the_wire() -> Result<(), Box<dyn StdError>> {
        let digest = "00".repeat(32);
        let old = serde_json::json!({"declaration":{"digest":digest,"server":0},"observation":{"digest":digest,"server":0},"domain":"D","control":"g","accessPoint":"AP","subnetwork":"S"});
        assert!(serde_json::from_value::<SourceRequest>(old.clone()).is_err());
        let mut current = old;
        current["namespaces"] = serde_json::json!({"data":[],"services":[]});
        assert!(serde_json::from_value::<SourceRequest>(current.clone()).is_err());
        current["namespaces"]["rules"] = serde_json::json!("iec71Edition2");
        assert!(serde_json::from_value::<SourceRequest>(current.clone()).is_err());
        current["namespaces"]["presenceRules"] = serde_json::json!("tr9010Edition1");
        assert!(serde_json::from_value::<SourceRequest>(current.clone()).is_ok());
        let mut old_rules = current.clone();
        old_rules["namespaces"]["rules"] = serde_json::json!("iec71Edition2Tr9010Edition1");
        assert!(serde_json::from_value::<SourceRequest>(old_rules).is_err());
        let mut amended = current.clone();
        amended["namespaces"]["presenceRules"] = serde_json::json!("iec71Amendment2020");
        assert!(serde_json::from_value::<SourceRequest>(amended).is_ok());
        let mut unknown_rules = current.clone();
        unknown_rules["namespaces"]["rules"] = serde_json::json!("latest");
        assert!(serde_json::from_value::<SourceRequest>(unknown_rules).is_err());
        current["namespaces"]["latest"] = serde_json::json!(true);
        assert!(serde_json::from_value::<SourceRequest>(current).is_err());
        Ok(())
    }
}
