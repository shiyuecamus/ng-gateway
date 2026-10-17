//! Bounded, immutable IEC 61850 NSD evidence, independent of publication editions.
//! Definitions preserve presence/array/service facts; parsing never grants runtime authority.

use crate::xml;
use std::{fmt, mem::size_of};

pub mod cdc;
mod facets;
pub mod instance;
pub mod logical_node;
pub mod namespace;
pub mod presence;
pub mod profile;
pub mod qualification;
pub mod schema;
pub mod set;
pub mod structure;

/// Explicit original role selects one schema root; opaque documents cannot be promoted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// NS defines a data namespace.
    Data,
    /// ServiceNS defines a mapping/service namespace.
    Service,
    /// ApplicableServiceNS defines versioned service applicability references.
    Applicability,
}

impl Role {
    /// Exact published document root; filenames and XML hints do not select a role.
    const fn root(self) -> &'static str {
        match self {
            Self::Data => "NS",
            Self::Service => "ServiceNS",
            Self::Applicability => "ApplicableServiceNS",
        }
    }
}

/// A data namespace alone owns namespace purpose and imported data definitions.
pub struct DataNamespace {
    /// Exact original code-component coordinates.
    pub component: ComponentIdentity,
    /// Original schema-defined purpose; the 2016 grammar establishes no purpose.
    pub purpose: Option<NamespaceType>,
    /// Original import relationships; no component is selected implicitly.
    pub dependencies: Vec<Dependency>,
}

/// An applicability file has its own version/date and no namespace identity.
pub struct ApplicationIdentity {
    /// Exact original unsigned file version.
    pub version: u32,
    /// Original schema-validated lexical date; it is not a trusted receive clock.
    pub date: Box<str>,
}

/// Every original has exactly one identity owner; data identities are never synthesized.
pub enum Identity {
    /// Data namespace coordinates, purpose and imports.
    Data(DataNamespace),
    /// A service namespace is a pinned component with no data namespace purpose.
    Service(ComponentIdentity),
    /// Applicability version/date are independent of namespace year/revision/release.
    Applicability(ApplicationIdentity),
}

impl Identity {
    /// Only actual namespace originals own a code-component identity.
    pub fn component(&self) -> Option<&ComponentIdentity> {
        match self {
            Self::Data(namespace) => Some(&namespace.component),
            Self::Service(component) => Some(component),
            Self::Applicability(_) => None,
        }
    }
    /// Check the semantic role before borrowing data namespace facts.
    pub fn data(&self) -> Option<&DataNamespace> {
        match self {
            Self::Data(namespace) => Some(namespace),
            Self::Service(_) | Self::Applicability(_) => None,
        }
    }
    /// The role is derived from the explicit validated original root.
    pub const fn role(&self) -> Role {
        match self {
            Self::Data(_) => Role::Data,
            Self::Service(_) => Role::Service,
            Self::Applicability(_) => Role::Applicability,
        }
    }
}

/// The exact NSD schema namespace is independent of every data-model namespace identity.
const XML_NAMESPACE: &str = "http://www.iec.ch/61850/2016/NSD";

/// Complete XML/model/work limits for one immutable code-component namespace.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum complete original NSD bytes.
    pub max_input_bytes: usize,
    /// Cumulative token/namespace/model checks; not an expanded array allowance.
    pub max_work: usize,
    /// Maximum retained XML elements, including documentary metadata.
    pub max_nodes: usize,
    /// Maximum XML element nesting.
    pub max_depth: usize,
    /// Complete compact model plus simultaneous XML/semantic arena construction.
    pub max_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_input_bytes: 4 * 1024 * 1024,
            max_work: 1_000_000,
            max_nodes: 65536,
            max_depth: 64,
            max_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Invalid source, unsupported semantics or admission failure returns no partial namespace.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Exact source byte offset is retained without copying the original source text.
    #[error("invalid NSD at byte {offset}: {reason}")]
    Invalid { offset: usize, reason: &'static str },
    /// A dialect or required extension cannot be interpreted safely.
    #[error("unsupported NSD at byte {offset}: {feature}")]
    Unsupported {
        offset: usize,
        feature: &'static str,
    },
    /// A cumulative count/work/storage policy denied construction.
    #[error("NSD {resource} exceeds limit {limit}")]
    Capacity {
        resource: &'static str,
        limit: usize,
    },
    /// Caller-owned cancellation/deadline authority has been withdrawn.
    #[error("NSD caller authority expired")]
    Cancelled,
    /// Duplicate definitions cannot be resolved by first-match selection.
    #[error("ambiguous NSD definition at byte {offset}")]
    Duplicate { offset: usize },
    /// A required dependency is absent or its exact namespace coordinates conflict.
    #[error("unresolved NSD dependency at byte {offset}: {reason}")]
    Dependency { offset: usize, reason: &'static str },
    /// A named reference is missing, has the wrong category, or is recursively defined.
    #[error("invalid NSD reference at byte {offset}: {reason}")]
    Reference { offset: usize, reason: &'static str },
    /// An actual namespace marker conflicts with the exact pinned original purpose.
    #[error("namespace transitional marker differs from pinned original purpose at byte {offset}")]
    NamespacePurpose { offset: usize },
}

impl From<xml::Error> for Error {
    /// Adapt XML failures at the actual NSD boundary; SCL errors never enter this model.
    fn from(value: xml::Error) -> Self {
        match value {
            xml::Error::LimitExceeded { resource, limit } => Self::Capacity { resource, limit },
            xml::Error::AllocationFailed => Self::Capacity {
                resource: "allocation",
                limit: 0,
            },
            xml::Error::Unsupported { offset, feature } => Self::Unsupported { offset, feature },
            xml::Error::Duplicate { offset, .. } => Self::Duplicate { offset },
            xml::Error::Xml { offset, reason } | xml::Error::Invalid { offset, reason } => {
                Self::Invalid { offset, reason }
            }
            xml::Error::Cancelled => Self::Cancelled,
            xml::Error::InvalidLimits(reason) => Self::Invalid { offset: 0, reason },
        }
    }
}

/// A data namespace is identified by id/year/revision, independently of component releases.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NamespaceIdentity {
    /// Full Basic-Latin namespace identifier.
    pub id: Box<str>,
    /// Namespace year constrained by the published NSD schema.
    pub version: u16,
    /// Namespace revision letter; schema omission means A.
    pub revision: char,
}

/// A pinned original code component has its own release and publication-stage evidence.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ComponentIdentity {
    /// The namespace defined by this particular immutable component.
    pub namespace: NamespaceIdentity,
    /// Code-component release; schema omission means 1.
    pub release: u8,
    /// The original publication stage, with only the schema's omitted IS default.
    pub publication_stage: PublicationStage,
}

/// A reference owns namespace coordinates and only its original component constraints.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Reference {
    /// Exact referenced namespace; a revision omission has the published A default.
    pub namespace: NamespaceIdentity,
    /// An explicit component release constraint, never borrowed from a document root.
    pub release: Option<u8>,
    /// An explicit stage constraint, independent of runtime or edition qualification.
    pub publication_stage: Option<PublicationStage>,
}

/// Namespace purpose is an original model fact, separate from publication stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamespaceType {
    /// A basic namespace.
    Basic,
    /// A domain namespace.
    Domain,
    /// A transitional namespace.
    Transitional,
    /// A product namespace.
    Product,
    /// A private namespace.
    Private,
}

impl fmt::Display for NamespaceType {
    /// Emit the exact schema token without inferring a namespace's purpose.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Basic => "basic",
            Self::Domain => "domain",
            Self::Transitional => "transitional",
            Self::Product => "product",
            Self::Private => "private",
        })
    }
}

impl TryFrom<&str> for NamespaceType {
    type Error = Error;
    /// Interpret only the exact schema-defined namespace-purpose tokens.
    fn try_from(value: &str) -> Result<Self, Error> {
        match value.trim_matches(facets::whitespace) {
            "basic" => Ok(Self::Basic),
            "domain" => Ok(Self::Domain),
            "transitional" => Ok(Self::Transitional),
            "product" => Ok(Self::Product),
            "private" => Ok(Self::Private),
            _ => Err(Error::Invalid {
                offset: 0,
                reason: "NSD namespace type",
            }),
        }
    }
}

/// The import relationship is independent of the pinned component release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DependencyType {
    /// This namespace depends on the imported definitions.
    DependsOn,
    /// This namespace includes the imported definitions.
    Includes,
    /// This namespace extends the imported definitions.
    Extends,
}

impl TryFrom<&str> for DependencyType {
    type Error = Error;
    /// Missing attributes use the selected schema default at their semantic owner.
    fn try_from(value: &str) -> Result<Self, Error> {
        match value.trim_matches(facets::whitespace) {
            "dependsOn" => Ok(Self::DependsOn),
            "includes" => Ok(Self::Includes),
            "extends" => Ok(Self::Extends),
            _ => Err(Error::Invalid {
                offset: 0,
                reason: "NSD dependency type",
            }),
        }
    }
}

/// An original import never chooses or synthesizes a component release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dependency {
    /// Exact schema-declared namespace identity.
    pub namespace: NamespaceIdentity,
    /// Original relationship, after applying only its schema default.
    pub kind: DependencyType,
}

/// An original publication stage is neither an edition nor runtime authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PublicationStage {
    /// Original publication stage WD.
    Wd,
    /// Original publication stage draftDC.
    DraftDc,
    /// Original publication stage DC.
    Dc,
    /// Original publication stage draftDC2.
    DraftDc2,
    /// Original publication stage DC2.
    Dc2,
    /// Original publication stage draftCD.
    DraftCd,
    /// Original publication stage CD.
    Cd,
    /// Original publication stage draftCD2.
    DraftCd2,
    /// Original publication stage CD2.
    Cd2,
    /// Original publication stage draftCD3.
    DraftCd3,
    /// Original publication stage CD3.
    Cd3,
    /// Original publication stage draftCDV.
    DraftCdv,
    /// Original publication stage CDV.
    Cdv,
    /// Original publication stage draftDTS.
    DraftDts,
    /// Original publication stage DTS.
    Dts,
    /// Original publication stage draftDTR.
    DraftDtr,
    /// Original publication stage DTR.
    Dtr,
    /// Original publication stage draftFDIS.
    DraftFdis,
    /// Original publication stage FDIS.
    Fdis,
    /// Original publication stage draftTS.
    DraftTs,
    /// Original publication stage TS.
    Ts,
    /// Original publication stage draftTR.
    DraftTr,
    /// Original publication stage TR.
    Tr,
    /// Original publication stage draftIS.
    DraftIs,
    /// Original publication stage IS.
    Is,
    /// Original publication stage CDPAS.
    Cdpas,
    /// Original publication stage DPAS.
    Dpas,
    /// Original publication stage PAS.
    Pas,
}

impl fmt::Display for PublicationStage {
    /// Emit the exact original schema token at its semantic owner.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Wd => "WD",
            Self::DraftDc => "draftDC",
            Self::Dc => "DC",
            Self::DraftDc2 => "draftDC2",
            Self::Dc2 => "DC2",
            Self::DraftCd => "draftCD",
            Self::Cd => "CD",
            Self::DraftCd2 => "draftCD2",
            Self::Cd2 => "CD2",
            Self::DraftCd3 => "draftCD3",
            Self::Cd3 => "CD3",
            Self::DraftCdv => "draftCDV",
            Self::Cdv => "CDV",
            Self::DraftDts => "draftDTS",
            Self::Dts => "DTS",
            Self::DraftDtr => "draftDTR",
            Self::Dtr => "DTR",
            Self::DraftFdis => "draftFDIS",
            Self::Fdis => "FDIS",
            Self::DraftTs => "draftTS",
            Self::Ts => "TS",
            Self::DraftTr => "draftTR",
            Self::Tr => "TR",
            Self::DraftIs => "draftIS",
            Self::Is => "IS",
            Self::Cdpas => "CDPAS",
            Self::Dpas => "DPAS",
            Self::Pas => "PAS",
        })
    }
}

impl PublicationStage {
    /// Each grammar admits only its own original publication-stage enumeration.
    pub const fn permitted_in(self, format: schema::Format) -> bool {
        matches!(format, schema::Format::V2017B6)
            || matches!(
                self,
                Self::Wd
                    | Self::Cd
                    | Self::Cdv
                    | Self::Dts
                    | Self::Dtr
                    | Self::Fdis
                    | Self::Ts
                    | Self::Tr
                    | Self::Is
            )
    }
}

impl TryFrom<&str> for PublicationStage {
    type Error = Error;
    /// Recognize exact tokens; the selected grammar is checked before model exposure.
    fn try_from(value: &str) -> Result<Self, Error> {
        match value.trim_matches(facets::whitespace) {
            "WD" => Ok(Self::Wd),
            "draftDC" => Ok(Self::DraftDc),
            "DC" => Ok(Self::Dc),
            "draftDC2" => Ok(Self::DraftDc2),
            "DC2" => Ok(Self::Dc2),
            "draftCD" => Ok(Self::DraftCd),
            "CD" => Ok(Self::Cd),
            "draftCD2" => Ok(Self::DraftCd2),
            "CD2" => Ok(Self::Cd2),
            "draftCD3" => Ok(Self::DraftCd3),
            "CD3" => Ok(Self::Cd3),
            "draftCDV" => Ok(Self::DraftCdv),
            "CDV" => Ok(Self::Cdv),
            "draftDTS" => Ok(Self::DraftDts),
            "DTS" => Ok(Self::Dts),
            "draftDTR" => Ok(Self::DraftDtr),
            "DTR" => Ok(Self::Dtr),
            "draftFDIS" => Ok(Self::DraftFdis),
            "FDIS" => Ok(Self::Fdis),
            "draftTS" => Ok(Self::DraftTs),
            "TS" => Ok(Self::Ts),
            "draftTR" => Ok(Self::DraftTr),
            "TR" => Ok(Self::Tr),
            "draftIS" => Ok(Self::DraftIs),
            "IS" => Ok(Self::Is),
            "CDPAS" => Ok(Self::Cdpas),
            "DPAS" => Ok(Self::Dpas),
            "PAS" => Ok(Self::Pas),
            _ => Err(Error::Invalid {
                offset: 0,
                reason: "NSD publication stage",
            }),
        }
    }
}

/// Every supported NSD element has an explicit semantic owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// Namespace identity and complete definitions.
    Namespace,
    /// Original service namespace identity and mapping definitions.
    ServiceNamespace,
    /// Versioned service applicability document; it has no namespace identity.
    Applicability,
    /// Original service type realization collection.
    ServiceTypeRealizations,
    /// One explicit realization and its ACSI type target.
    ServiceTypeRealization,
    /// Original service constructed attribute collection.
    ServiceConstructedAttributes,
    /// One service constructed attribute and its parameterized fields.
    ServiceConstructedAttribute,
    /// Original service CDC mapping collection.
    ServiceCdcs,
    /// Original target CDC/variant and service fields.
    ServiceCdc,
    /// One original service field, including its underlying parameter type.
    ServiceDataAttribute,
    /// Explicit service namespace usage and applicable data namespaces.
    ServiceUsage,
    /// Original applicability reference with any explicit component constraints.
    AppliesTo,
    /// Original copyright declaration.
    Copyright,
    /// Complete original notice text.
    Notice,
    /// Original license metadata and text.
    License,
    /// Namespace history, checked independently of current coordinates.
    Changes,
    /// Exact namespace dependency.
    DependsOn,
    /// Basic-type definition collection.
    BasicTypes,
    /// Abstract primitive name; wire mapping remains a separate obligation.
    BasicType,
    /// Functional-constraint collection.
    FunctionalConstraints,
    /// One FC with its original service/data-set eligibility.
    FunctionalConstraint,
    /// FC service collection.
    ApplicableServices,
    /// Explicit service name.
    Service,
    /// Original control-block membership eligibility.
    DataSetMemberOf,
    /// Presence-condition declaration collection.
    PresenceConditions,
    /// Named condition; parsing does not turn an unevaluated condition into permission.
    PresenceCondition,
    /// Enumeration collection.
    Enumerations,
    /// Named enum definition.
    Enumeration,
    /// Exact enum ordinal/label, including obsolete labels.
    Literal,
    /// Constructed-attribute collection.
    ConstructedAttributes,
    /// Complete structured attribute definition.
    ConstructedAttribute,
    /// Complete original structured field definition.
    SubDataAttribute,
    /// Common data-class collection.
    Cdcs,
    /// Named CDC and its distinct optional variant.
    Cdc,
    /// Original DA type/FC/presence/array/trigger facts.
    DataAttribute,
    /// Original nested data-object definition.
    SubDataObject,
    /// Original service parameter definition.
    ServiceParameter,
    /// Logical-node definition collection.
    LnClasses,
    /// Named abstract LN class and its exact base relationship.
    AbstractLnClass,
    /// Named concrete LN class and its exact base relationship.
    LnClass,
    /// Complete original DO/presence/underlying-type facts.
    DataObject,
    /// Abbreviation collection.
    Abbreviations,
    /// Original abbreviation and its documentary reference.
    Abbreviation,
}

impl TryFrom<&str> for Kind {
    type Error = Error;
    /// Unknown elements are rejected, never silently discarded from a namespace model.
    fn try_from(value: &str) -> Result<Self, Error> {
        match value {
            "NS" => Ok(Self::Namespace),
            "ServiceNS" => Ok(Self::ServiceNamespace),
            "ApplicableServiceNS" => Ok(Self::Applicability),
            "ServiceTypeRealizations" => Ok(Self::ServiceTypeRealizations),
            "ServiceTypeRealization" => Ok(Self::ServiceTypeRealization),
            "ServiceConstructedAttributes" => Ok(Self::ServiceConstructedAttributes),
            "ServiceConstructedAttribute" => Ok(Self::ServiceConstructedAttribute),
            "ServiceCDCs" => Ok(Self::ServiceCdcs),
            "ServiceCDC" => Ok(Self::ServiceCdc),
            "ServiceDataAttribute" => Ok(Self::ServiceDataAttribute),
            "ServiceNsUsage" => Ok(Self::ServiceUsage),
            "AppliesTo" => Ok(Self::AppliesTo),
            "Copyright" => Ok(Self::Copyright),
            "Notice" => Ok(Self::Notice),
            "License" => Ok(Self::License),
            "Changes" => Ok(Self::Changes),
            "DependsOn" => Ok(Self::DependsOn),
            "BasicTypes" => Ok(Self::BasicTypes),
            "BasicType" => Ok(Self::BasicType),
            "FunctionalConstraints" => Ok(Self::FunctionalConstraints),
            "FunctionalConstraint" => Ok(Self::FunctionalConstraint),
            "ApplicableServices" => Ok(Self::ApplicableServices),
            "Service" => Ok(Self::Service),
            "DataSetMemberOf" => Ok(Self::DataSetMemberOf),
            "PresenceConditions" => Ok(Self::PresenceConditions),
            "PresenceCondition" => Ok(Self::PresenceCondition),
            "Enumerations" => Ok(Self::Enumerations),
            "Enumeration" => Ok(Self::Enumeration),
            "Literal" => Ok(Self::Literal),
            "ConstructedAttributes" => Ok(Self::ConstructedAttributes),
            "ConstructedAttribute" => Ok(Self::ConstructedAttribute),
            "SubDataAttribute" => Ok(Self::SubDataAttribute),
            "CDCs" => Ok(Self::Cdcs),
            "CDC" => Ok(Self::Cdc),
            "DataAttribute" => Ok(Self::DataAttribute),
            "SubDataObject" => Ok(Self::SubDataObject),
            "ServiceParameter" => Ok(Self::ServiceParameter),
            "LNClasses" => Ok(Self::LnClasses),
            "AbstractLNClass" => Ok(Self::AbstractLnClass),
            "LNClass" => Ok(Self::LnClass),
            "DataObject" => Ok(Self::DataObject),
            "Abbreviations" => Ok(Self::Abbreviations),
            "Abbreviation" => Ok(Self::Abbreviation),
            _ => Err(Error::Unsupported {
                offset: 0,
                feature: "NSD element kind",
            }),
        }
    }
}

/// One owned semantic node moves decoded attributes/text from the transient XML arena.
struct Node {
    /// Recognized NSD element, independent of XML prefix spelling.
    kind: Kind,
    /// Original byte offset for concrete conflict diagnostics.
    offset: usize,
    /// Complete schema-normalized unqualified facts; defaults are not inserted here.
    attributes: Vec<xml::Attribute>,
    /// Original complete notice/license content.
    text: String,
    /// Original first child index in this same immutable arena.
    first_child: Option<usize>,
    /// Original next sibling index; no definition expansion occurs.
    next_sibling: Option<usize>,
    /// Parsed applicability coordinates make duplicate checks semantic and allocation-free.
    reference: Option<Reference>,
}

impl Node {
    /// Borrow one schema-normalized fact without constructing another attribute map.
    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|value| value.name.as_ref() == name)
            .map(|value| value.value.as_ref())
    }
    /// Reject missing/empty required semantic facts at the source location.
    fn required(&self, name: &str) -> Result<&str, Error> {
        self.attribute(name)
            .filter(|value| !value.is_empty())
            .ok_or(Error::Invalid {
                offset: self.offset,
                reason: "required NSD attribute is absent or empty",
            })
    }
}

/// Complete namespace evidence keeps original definitions, conditions and service scopes.
pub struct Document {
    /// Exact schema grammar selected by complete original root coordinates.
    format: schema::Format,
    /// One role-specific original identity; applicability never has a namespace.
    identity: Identity,
    /// Complete compact logical reservation, including arena/index/metadata ownership.
    retained_bytes: usize,
    /// All recognized original elements remain in one immutable owned arena.
    nodes: Vec<Node>,
    /// Sorted definition locations avoid repeated linear scans during qualification.
    definitions: Vec<usize>,
}

/// A borrowed original definition cannot outlive its admitted namespace owner.
#[derive(Clone, Copy)]
pub struct Definition<'a> {
    /// The complete immutable namespace arena owning this definition.
    document: &'a Document,
    /// One exact source position, distinct from other variants and namespaces.
    index: usize,
}

impl<'a> Definition<'a> {
    /// Exact immutable arena ownership is stronger than equal namespace coordinates.
    pub(crate) fn owned_by(&self, document: &Document) -> bool {
        std::ptr::eq(self.document, document)
    }

    /// Borrow the exact identity owner without promoting an applicability file.
    pub fn identity(&self) -> &'a Identity {
        &self.document.identity
    }
    /// A data or service definition has a component; applicability does not.
    pub fn component(&self) -> Option<&'a ComponentIdentity> {
        self.document.identity.component()
    }
    /// Original byte offset identifies a concrete conflict without copying source text.
    pub fn offset(&self) -> usize {
        self.document.nodes[self.index].offset
    }
    /// Semantic kind of this original definition/member.
    pub fn kind(&self) -> Kind {
        self.document.nodes[self.index].kind
    }
    /// Borrow a schema-normalized original attribute; absence is not a synthesized default.
    pub fn attribute(&self, name: &str) -> Option<&'a str> {
        self.document.nodes[self.index].attribute(name)
    }
    /// Borrow actual applicability coordinates without synthesizing a namespace owner.
    pub fn reference(&self) -> Option<&'a Reference> {
        self.document.nodes[self.index].reference.as_ref()
    }
    /// Borrow complete documentary text without changing its original ownership.
    pub fn text(&self) -> &'a str {
        &self.document.nodes[self.index].text
    }
    /// Iterate actual direct children in their original order.
    pub fn children(&self) -> impl Iterator<Item = Definition<'a>> {
        std::iter::successors(self.document.nodes[self.index].first_child, |index| {
            self.document.nodes[*index].next_sibling
        })
        .map(|index| Definition {
            document: self.document,
            index,
        })
    }
}

impl Document {
    /// Borrow the grammar identity without conflating it with component coordinates.
    pub fn format(&self) -> schema::Format {
        self.format
    }
    /// Borrow immutable role-specific identity and dependency facts.
    pub fn identity(&self) -> &Identity {
        &self.identity
    }
    /// Complete conservative construction/retention admission for this immutable model.
    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }
    /// Parse the exact NSD dialect into a complete bounded immutable model.
    pub fn parse(
        input: &[u8],
        role: Role,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Self, Error> {
        checkpoint()?;
        if limits.max_depth == 0
            || limits.max_depth > 512
            || limits.max_nodes == 0
            || limits.max_bytes == 0
            || limits.max_work == 0
        {
            return Err(Error::Invalid {
                offset: 0,
                reason: "invalid NSD resource limits",
            });
        }
        let mut denied = None;
        let xml = xml::Document::parse(
            input,
            xml::Dialect {
                namespace: XML_NAMESPACE,
                root: role.root(),
                normalized_strings: &[],
            },
            xml::Limits {
                max_input_bytes: limits.max_input_bytes,
                max_events: limits.max_work,
                max_work: limits.max_work,
                max_xml_nodes: limits.max_nodes,
                max_xml_depth: limits.max_depth,
                max_token_bytes: 64 * 1024,
                max_attributes_per_node: 64,
                max_decoded_bytes: limits.max_bytes,
                max_namespace_work: limits.max_work,
                max_allocation_bytes: limits.max_bytes,
            },
            &mut || {
                checkpoint().map_err(|error| {
                    denied = Some(error);
                    xml::Error::Cancelled
                })
            },
        )
        .map_err(|error| denied.take().unwrap_or_else(|| error.into()))?;
        checkpoint()?;
        let initial = xml.charged_bytes();
        let mut initial_work = xml.charged_work();
        let raw = xml.into_nodes();
        let mut charged = size_of::<Self>()
            .checked_add(initial)
            .ok_or(Error::Capacity {
                resource: "XML/model construction",
                limit: limits.max_bytes,
            })?
            .checked_add(
                raw.capacity()
                    .checked_mul(size_of::<xml::Node<'_>>())
                    .ok_or(Error::Capacity {
                        resource: "XML arena",
                        limit: limits.max_bytes,
                    })?,
            )
            .ok_or(Error::Capacity {
                resource: "model bytes",
                limit: limits.max_bytes,
            })?;
        for node in &raw {
            checkpoint()?;
            charge(
                &mut charged,
                node.attributes.capacity() * size_of::<xml::Attribute>() + node.text.capacity(),
                limits.max_bytes,
            )?;
            for attribute in &node.attributes {
                charge(
                    &mut charged,
                    attribute.name.len() + attribute.value.len(),
                    limits.max_bytes,
                )?;
            }
        }
        charge(
            &mut charged,
            raw.len()
                .checked_mul(size_of::<Node>() + size_of::<usize>())
                .ok_or(Error::Capacity {
                    resource: "semantic arena",
                    limit: limits.max_bytes,
                })?,
            limits.max_bytes,
        )?;
        let mut nodes = Vec::new();
        nodes
            .try_reserve_exact(raw.len())
            .map_err(|_| Error::Capacity {
                resource: "semantic allocation",
                limit: limits.max_bytes,
            })?;
        for mut node in raw {
            checkpoint()?;
            let name = node.name.ok_or(Error::Unsupported {
                offset: node.offset,
                feature: "foreign NSD element semantics",
            })?;
            let kind = Kind::try_from(name).map_err(|_| Error::Unsupported {
                offset: node.offset,
                feature: "NSD element kind",
            })?;
            facets::normalize(
                kind,
                node.offset,
                &mut node.attributes,
                &mut charged,
                &mut initial_work,
                limits,
                checkpoint,
            )?;
            nodes.push(Node {
                kind,
                offset: node.offset,
                attributes: node.attributes,
                text: node.text,
                first_child: node.first_child,
                next_sibling: node.next_sibling,
                reference: None,
            });
        }
        let format = schema::Format::try_from(&nodes[0])?;
        for node in &mut nodes {
            spend(
                &mut initial_work,
                1 + node.attributes.len(),
                limits.max_work,
                checkpoint,
            )?;
            if matches!(node.kind, Kind::ServiceUsage | Kind::AppliesTo) {
                spend(
                    &mut initial_work,
                    node.required("id")?.len()
                        + node
                            .attributes
                            .iter()
                            .map(|attribute| attribute.value.len())
                            .sum::<usize>(),
                    limits.max_work,
                    checkpoint,
                )?;
                charge(&mut charged, node.required("id")?.len(), limits.max_bytes)?;
                node.reference = Some(Reference::try_from((&*node, format))?);
            }
        }
        let identity =
            match role {
                Role::Data | Role::Service => {
                    charge(
                        &mut charged,
                        nodes[0].required("id")?.len(),
                        limits.max_bytes,
                    )?;
                    let component = ComponentIdentity::try_from(&nodes[0])?;
                    if role == Role::Data {
                        let purpose = match format {
                            schema::Format::V2016 => None,
                            schema::Format::V2017B5 | schema::Format::V2017B6 => {
                                Some(NamespaceType::try_from(
                                    nodes[0].attribute("namespaceType").unwrap_or("basic"),
                                )?)
                            }
                        };
                        Identity::Data(DataNamespace {
                            component,
                            purpose,
                            dependencies: Vec::new(),
                        })
                    } else {
                        Identity::Service(component)
                    }
                }
                Role::Applicability => {
                    let version = nodes[0].required("version")?.parse::<u32>().map_err(|_| {
                        Error::Invalid {
                            offset: nodes[0].offset,
                            reason: "applicability file version",
                        }
                    })?;
                    let date = nodes[0].required("date")?;
                    if date.len() > 128 || !date.is_ascii() {
                        return Err(Error::Invalid {
                            offset: nodes[0].offset,
                            reason: "applicability definition date",
                        });
                    }
                    charge(&mut charged, date.len(), limits.max_bytes)?;
                    Identity::Applicability(ApplicationIdentity {
                        version,
                        date: date.into(),
                    })
                }
            };
        let mut value = Self {
            format,
            identity,
            retained_bytes: charged,
            nodes,
            definitions: Vec::new(),
        };
        value.validate(limits, initial_work, checkpoint)?;
        Ok(value)
    }

    /// Resolve an exact definition and optional CDC variant without first-match fallback.
    pub fn definition(
        &self,
        kind: Kind,
        name: &str,
        variant: Option<&str>,
    ) -> Option<Definition<'_>> {
        self.definitions
            .binary_search_by(|index| {
                key(&self.nodes[*index], self.format).cmp(&(
                    kind,
                    name,
                    variant.unwrap_or(""),
                    0,
                    '\0',
                    None,
                    None,
                ))
            })
            .ok()
            .map(|position| Definition {
                document: self,
                index: self.definitions[position],
            })
    }

    /// Traverse exact root metadata, retaining original notice/license and namespace history.
    pub fn root(&self) -> Definition<'_> {
        Definition {
            document: self,
            index: 0,
        }
    }

    /// Validate the complete recognized tree before exposing any original definition.
    fn validate(
        &mut self,
        limits: Limits,
        initial_work: usize,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut work = initial_work;
        self.definitions
            .try_reserve_exact(self.nodes.len())
            .map_err(|_| Error::Capacity {
                resource: "definition index allocation",
                limit: limits.max_bytes,
            })?;
        let mut children = Vec::new();
        for (index, node) in self.nodes.iter().enumerate() {
            spend(
                &mut work,
                1 + node.attributes.len(),
                limits.max_work,
                checkpoint,
            )?;
            node.validate(self.format)?;
            children.clear();
            for child in
                std::iter::successors(node.first_child, |child| self.nodes[*child].next_sibling)
            {
                spend(&mut work, 1, limits.max_work, checkpoint)?;
                if !allows(node.kind, self.nodes[child].kind) {
                    return Err(Error::Invalid {
                        offset: self.nodes[child].offset,
                        reason: "NSD parent/child relationship",
                    });
                }
                if matches!(
                    self.nodes[child].kind,
                    Kind::DataAttribute | Kind::SubDataAttribute | Kind::ServiceDataAttribute
                ) && self.nodes[child].attribute("type").is_none()
                {
                    let parameterized = node.parameterizes(&self.nodes[child]);
                    if !parameterized {
                        return Err(Error::Invalid {
                            offset: self.nodes[child].offset,
                            reason: "NSD absent type lacks a parameterized CDC owner",
                        });
                    }
                }
                reserve(&mut children, &mut self.retained_bytes, limits.max_bytes)?;
                children.push(child);
            }
            spend(
                &mut work,
                children
                    .len()
                    .saturating_mul(children.len().max(1).ilog2() as usize + 1)
                    .saturating_mul(6),
                limits.max_work,
                checkpoint,
            )?;
            children.sort_unstable_by(|a, b| {
                key(&self.nodes[*a], self.format).cmp(&key(&self.nodes[*b], self.format))
            });
            for pair in children.windows(2) {
                if key(&self.nodes[pair[0]], self.format) == key(&self.nodes[pair[1]], self.format)
                {
                    return Err(Error::Duplicate {
                        offset: self.nodes[pair[1]].offset,
                    });
                }
            }
            if node.kind == Kind::Cdc {
                children.sort_unstable_by_key(|child| self.nodes[*child].attribute("name"));
                for pair in children.windows(2) {
                    if self.nodes[pair[0]].attribute("name")
                        == self.nodes[pair[1]].attribute("name")
                    {
                        return Err(Error::Duplicate {
                            offset: self.nodes[pair[1]].offset,
                        });
                    }
                }
            }
            if node.kind == Kind::Enumeration {
                children.sort_unstable_by_key(|child| {
                    self.nodes[*child]
                        .attribute("literalVal")?
                        .parse::<i32>()
                        .ok()
                });
                for pair in children.windows(2) {
                    let ordinal = |child: usize| {
                        self.nodes[child]
                            .attribute("literalVal")?
                            .parse::<i32>()
                            .ok()
                    };
                    if ordinal(pair[0]) == ordinal(pair[1]) {
                        return Err(Error::Duplicate {
                            offset: self.nodes[pair[1]].offset,
                        });
                    }
                }
            }
            if node.kind == Kind::Copyright {
                let required: &[Kind] = &[Kind::Notice, Kind::License];
                if required.iter().any(|kind| {
                    !children
                        .iter()
                        .any(|child| self.nodes[*child].kind == *kind)
                }) {
                    return Err(Error::Invalid {
                        offset: node.offset,
                        reason: "NSD copyright notice or license is absent",
                    });
                }
            }
            if is_definition(node.kind) {
                self.definitions.push(index);
            }
            if node.kind == Kind::DependsOn {
                charge(
                    &mut self.retained_bytes,
                    node.required("id")?.len(),
                    limits.max_bytes,
                )?;
                let Identity::Data(namespace) = &mut self.identity else {
                    return Err(Error::Invalid {
                        offset: node.offset,
                        reason: "dependency has no data namespace owner",
                    });
                };
                reserve(
                    &mut namespace.dependencies,
                    &mut self.retained_bytes,
                    limits.max_bytes,
                )?;
                namespace.dependencies.push(Dependency {
                    namespace: NamespaceIdentity::try_from(node)?,
                    kind: DependencyType::try_from(
                        node.attribute("dependencyType").unwrap_or("dependsOn"),
                    )?,
                });
            }
        }
        spend(
            &mut work,
            self.definitions
                .len()
                .saturating_mul(self.definitions.len().max(1).ilog2() as usize + 1)
                .saturating_mul(2),
            limits.max_work,
            checkpoint,
        )?;
        self.definitions.sort_unstable_by(|a, b| {
            key(&self.nodes[*a], self.format).cmp(&key(&self.nodes[*b], self.format))
        });
        for pair in self.definitions.windows(2) {
            if key(&self.nodes[pair[0]], self.format) == key(&self.nodes[pair[1]], self.format) {
                return Err(Error::Duplicate {
                    offset: self.nodes[pair[1]].offset,
                });
            }
        }
        checkpoint()?;
        Ok(())
    }
}

/// Charge actual compact metadata without expanding arrays or inherited definitions.
fn charge(used: &mut usize, bytes: usize, limit: usize) -> Result<(), Error> {
    *used = used
        .checked_add(bytes)
        .filter(|value| *value <= limit)
        .ok_or(Error::Capacity {
            resource: "model bytes",
            limit,
        })?;
    Ok(())
}

/// Admit geometric scratch/dependency capacity before allocating it.
fn reserve<T>(values: &mut Vec<T>, used: &mut usize, limit: usize) -> Result<(), Error> {
    if values.len() < values.capacity() {
        return Ok(());
    }
    let capacity = values
        .capacity()
        .checked_mul(2)
        .filter(|value| *value >= 4)
        .unwrap_or(4);
    charge(
        used,
        capacity
            .checked_mul(size_of::<T>())
            .ok_or(Error::Capacity {
                resource: "collection capacity",
                limit,
            })?,
        limit,
    )?;
    values
        .try_reserve_exact(capacity - values.len())
        .map_err(|_| Error::Capacity {
            resource: "collection allocation",
            limit,
        })?;
    if values.capacity() > capacity {
        charge(
            used,
            (values.capacity() - capacity)
                .checked_mul(size_of::<T>())
                .ok_or(Error::Capacity {
                    resource: "collection capacity",
                    limit,
                })?,
            limit,
        )?;
    }
    Ok(())
}

/// One cumulative cancellation-aware semantic work budget covers every original node.
fn spend(
    used: &mut usize,
    amount: usize,
    limit: usize,
    checkpoint: &mut dyn FnMut() -> Result<(), Error>,
) -> Result<(), Error> {
    checkpoint()?;
    *used = used
        .checked_add(amount)
        .filter(|value| *value <= limit)
        .ok_or(Error::Capacity {
            resource: "semantic work",
            limit,
        })?;
    Ok(())
}

/// Select only a complete supported schema identity, independently of model coordinates.
impl TryFrom<&Node> for schema::Format {
    type Error = Error;

    /// Only complete, published schema tuples select a grammar; URI alone is insufficient.
    fn try_from(root: &Node) -> Result<Self, Error> {
        match (
            root.attribute("nsdVersion"),
            root.attribute("nsdRevision"),
            root.attribute("nsdRelease"),
        ) {
            (None, None, None) => Ok(Self::V2016),
            (Some(year), Some(revision), Some(release))
                if year.parse::<u16>() == Ok(2017)
                    && revision == "B"
                    && release.parse::<u8>() == Ok(5) =>
            {
                Ok(Self::V2017B5)
            }
            (Some(year), Some(revision), Some(release))
                if year.parse::<u16>() == Ok(2017)
                    && revision == "B"
                    && release.parse::<u8>() == Ok(6) =>
            {
                Ok(Self::V2017B6)
            }
            _ => Err(Error::Unsupported {
                offset: root.offset,
                feature: "partial or unsupported NSD schema coordinates",
            }),
        }
    }
}

/// Apply namespace coordinate defaults independently of the schema's own coordinates.
impl TryFrom<&Node> for NamespaceIdentity {
    type Error = Error;

    fn try_from(node: &Node) -> Result<Self, Error> {
        let id = node.required("id")?;
        if id.len() > 255 || !id.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
            return Err(Error::Invalid {
                offset: node.offset,
                reason: "NSD namespace identifier",
            });
        }
        let version: u16 = node
            .required("version")?
            .parse()
            .map_err(|_| Error::Invalid {
                offset: node.offset,
                reason: "NSD namespace version",
            })?;
        if !(2002..=2099).contains(&version) {
            return Err(Error::Invalid {
                offset: node.offset,
                reason: "NSD namespace version",
            });
        }
        let revision = node.attribute("revision").unwrap_or("A");
        if revision.len() != 1 || !revision.as_bytes()[0].is_ascii_uppercase() {
            return Err(Error::Invalid {
                offset: node.offset,
                reason: "NSD namespace revision",
            });
        }
        Ok(Self {
            id: id.into(),
            version,
            revision: char::from(revision.as_bytes()[0]),
        })
    }
}

impl TryFrom<&Node> for ComponentIdentity {
    type Error = Error;

    /// Only an NS root owns the schema's component release/stage defaults.
    fn try_from(node: &Node) -> Result<Self, Error> {
        let namespace = NamespaceIdentity::try_from(node)?;
        let release = node
            .attribute("release")
            .unwrap_or("1")
            .parse::<u8>()
            .ok()
            .filter(|release| *release != 0)
            .ok_or(Error::Invalid {
                offset: node.offset,
                reason: "NSD namespace release",
            })?;
        let publication_stage =
            PublicationStage::try_from(node.attribute("publicationStage").unwrap_or("IS"))
                .map_err(|_| Error::Invalid {
                    offset: node.offset,
                    reason: "NSD publication stage",
                })?;
        Ok(Self {
            namespace,
            release,
            publication_stage,
        })
    }
}

impl TryFrom<(&Node, schema::Format)> for Reference {
    type Error = Error;
    /// Reference defaults belong to their declared grammar/role, never another root.
    fn try_from((node, format): (&Node, schema::Format)) -> Result<Self, Error> {
        let namespace = NamespaceIdentity::try_from(node)?;
        let release = node
            .attribute("release")
            .map(|value| {
                value
                    .parse::<u8>()
                    .ok()
                    .filter(|release| *release != 0)
                    .ok_or(Error::Invalid {
                        offset: node.offset,
                        reason: "applicability component release",
                    })
            })
            .transpose()?;
        let publication_stage = node
            .attribute("publicationStage")
            .map(PublicationStage::try_from)
            .transpose()?;
        // The original 2016 ServiceNsUsage is a component reference. Later
        // grammars intentionally identify only its namespace; AppliesTo keeps
        // its explicit optional component constraints and cannot inherit them.
        let component_default = node.kind == Kind::ServiceUsage && format == schema::Format::V2016;
        Ok(Self {
            namespace,
            release: release.or(component_default.then_some(1)),
            publication_stage: publication_stage
                .or(component_default.then_some(PublicationStage::Is)),
        })
    }
}

/// Stable definition identity includes CDC variants, never enum ordinals or FC heuristics.
fn key(
    node: &Node,
    format: schema::Format,
) -> (
    Kind,
    &str,
    &str,
    u16,
    char,
    Option<u8>,
    Option<PublicationStage>,
) {
    if let Some(reference) = &node.reference {
        return (
            node.kind,
            &reference.namespace.id,
            "",
            reference.namespace.version,
            reference.namespace.revision,
            reference.release,
            reference.publication_stage,
        );
    }
    (
        node.kind,
        node.attribute("name")
            .or_else(|| node.attribute("cdc"))
            .or_else(|| node.attribute("abbreviation"))
            .or_else(|| node.attribute("id"))
            .or_else(|| node.attribute("cb"))
            .unwrap_or(""),
        if node.kind == Kind::Literal && format != schema::Format::V2016 {
            if node.truth("deprecated") {
                "deprecated"
            } else {
                "current"
            }
        } else {
            node.attribute("variant").unwrap_or("")
        },
        0,
        '\0',
        None,
        None,
    )
}

/// Only namespace-level named definitions enter the lookup index.
fn is_definition(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::BasicType
            | Kind::Enumeration
            | Kind::ConstructedAttribute
            | Kind::Cdc
            | Kind::AbstractLnClass
            | Kind::LnClass
            | Kind::PresenceCondition
            | Kind::FunctionalConstraint
            | Kind::ServiceTypeRealization
            | Kind::ServiceConstructedAttribute
            | Kind::ServiceCdc
    )
}

/// The NSD dialect has explicit structural relationships; future constructs fail closed.
fn allows(parent: Kind, child: Kind) -> bool {
    match parent {
        Kind::ServiceNamespace => matches!(
            child,
            Kind::Copyright
                | Kind::Changes
                | Kind::FunctionalConstraints
                | Kind::PresenceConditions
                | Kind::Abbreviations
                | Kind::ServiceTypeRealizations
                | Kind::ServiceConstructedAttributes
                | Kind::ServiceCdcs
        ),
        Kind::Applicability => matches!(child, Kind::Copyright | Kind::ServiceUsage),
        Kind::ServiceUsage => child == Kind::AppliesTo,
        Kind::ServiceTypeRealizations => child == Kind::ServiceTypeRealization,
        Kind::ServiceTypeRealization | Kind::ServiceConstructedAttribute => {
            child == Kind::SubDataAttribute
        }
        Kind::ServiceConstructedAttributes => child == Kind::ServiceConstructedAttribute,
        Kind::ServiceCdcs => child == Kind::ServiceCdc,
        Kind::ServiceCdc => child == Kind::ServiceDataAttribute,
        Kind::Namespace => matches!(
            child,
            Kind::Copyright
                | Kind::Changes
                | Kind::DependsOn
                | Kind::BasicTypes
                | Kind::FunctionalConstraints
                | Kind::PresenceConditions
                | Kind::Enumerations
                | Kind::ConstructedAttributes
                | Kind::Cdcs
                | Kind::LnClasses
                | Kind::Abbreviations
        ),
        Kind::Copyright => matches!(child, Kind::Notice | Kind::License),
        Kind::BasicTypes => child == Kind::BasicType,
        Kind::FunctionalConstraints => child == Kind::FunctionalConstraint,
        Kind::FunctionalConstraint => child == Kind::ApplicableServices,
        Kind::ApplicableServices => matches!(child, Kind::Service | Kind::DataSetMemberOf),
        Kind::PresenceConditions => child == Kind::PresenceCondition,
        Kind::Enumerations => child == Kind::Enumeration,
        Kind::Enumeration => child == Kind::Literal,
        Kind::ConstructedAttributes => child == Kind::ConstructedAttribute,
        Kind::ConstructedAttribute => child == Kind::SubDataAttribute,
        Kind::Cdcs => child == Kind::Cdc,
        Kind::Cdc => matches!(
            child,
            Kind::DataAttribute | Kind::SubDataObject | Kind::ServiceParameter
        ),
        Kind::LnClasses => matches!(child, Kind::AbstractLnClass | Kind::LnClass),
        Kind::AbstractLnClass | Kind::LnClass => child == Kind::DataObject,
        Kind::Abbreviations => child == Kind::Abbreviation,
        _ => false,
    }
}

/// Validate original coordinate/type/presence facts without granting runtime permission.
impl Node {
    fn validate(&self, format: schema::Format) -> Result<(), Error> {
        let node = self;
        if node.kind == Kind::ServiceTypeRealization && format != schema::Format::V2016 {
            node.required("realize")?;
        }
        if node.kind == Kind::ServiceUsage
            && format != schema::Format::V2016
            && (node.attribute("release").is_some() || node.attribute("publicationStage").is_some())
        {
            return Err(Error::Invalid {
                offset: node.offset,
                reason: "service usage component constraints are not in this grammar",
            });
        }
        if let Some(stage) = node.attribute("publicationStage") {
            if !PublicationStage::try_from(stage)?.permitted_in(format) {
                return Err(Error::Invalid {
                    offset: node.offset,
                    reason: "publication stage is not defined by the selected NSD grammar",
                });
            }
        }
        if format == schema::Format::V2016
            && [
                "namespaceType",
                "dependencyType",
                "underlyingControlType",
                "appVersion",
                "mergedNamespaces",
                "realize",
            ]
            .iter()
            .any(|name| node.attribute(name).is_some())
        {
            return Err(Error::Unsupported {
                offset: node.offset,
                feature: "2017B5 attribute in a 2016 grammar",
            });
        }
        if node.kind == Kind::DependsOn
            && (node.attribute("release").is_some() || node.attribute("publicationStage").is_some())
        {
            return Err(Error::Unsupported { offset: node.offset, feature: "DependsOn component constraints; explicit component pins are required separately" });
        }
        if node.kind == Kind::Changes {
            let year: u16 = node
                .required("version")?
                .parse()
                .map_err(|_| Error::Invalid {
                    offset: node.offset,
                    reason: "NSD history namespace version",
                })?;
            if !(2002..=2099).contains(&year) {
                return Err(Error::Invalid {
                    offset: node.offset,
                    reason: "NSD history namespace version",
                });
            }
            if let Some(revision) = node.attribute("revision") {
                if revision.len() != 1 || !revision.as_bytes()[0].is_ascii_uppercase() {
                    return Err(Error::Invalid {
                        offset: node.offset,
                        reason: "NSD history namespace revision",
                    });
                }
            }
        }
        if is_definition(node.kind)
            || matches!(
                node.kind,
                Kind::SubDataAttribute
                    | Kind::DataAttribute
                    | Kind::SubDataObject
                    | Kind::ServiceParameter
                    | Kind::DataObject
                    | Kind::Literal
                    | Kind::Abbreviation
                    | Kind::Service
                    | Kind::ServiceDataAttribute
            )
        {
            let name = if node.kind == Kind::Literal {
                node.attribute("name").ok_or(Error::Invalid {
                    offset: node.offset,
                    reason: "NSD literal label is absent",
                })?
            } else if node.kind == Kind::ServiceCdc {
                node.required("cdc")?
            } else if node.kind == Kind::FunctionalConstraint {
                node.required("abbreviation")?
            } else {
                node.required("name")?
            };
            let invalid = if node.kind == Kind::Literal {
                name.chars().count() > 127
            } else {
                name.len() > 255 || name.chars().any(char::is_control)
            };
            if invalid {
                return Err(Error::Invalid {
                    offset: node.offset,
                    reason: "NSD definition name",
                });
            }
        }
        if matches!(node.kind, Kind::SubDataObject | Kind::DataObject) {
            node.required("type")?;
        }
        if node.kind == Kind::Literal {
            node.required("literalVal")?
                .parse::<i32>()
                .map_err(|_| Error::Invalid {
                    offset: node.offset,
                    reason: "NSD enum signed ordinal",
                })?;
        }
        if matches!(node.kind, Kind::DataAttribute | Kind::ServiceDataAttribute) {
            node.required("fc")?;
        }
        for attribute in &node.attributes {
            if matches!(
                attribute.name.as_ref(),
                "dchg"
                    | "qchg"
                    | "dupd"
                    | "isArray"
                    | "deprecated"
                    | "transient"
                    | "canHaveLOG"
                    | "enumParameterized"
                    | "typeKindParameterized"
                    | "isExtension"
                    | "statistics"
                    | "informative"
            ) && !matches!(attribute.value.as_ref(), "true" | "false" | "1" | "0")
            {
                return Err(Error::Invalid {
                    offset: node.offset,
                    reason: "NSD boolean fact",
                });
            }
        }
        for attribute in ["typeKind", "underlyingTypeKind"] {
            if let Some(value) = node.attribute(attribute) {
                if !(matches!(value, "BASIC" | "ENUMERATED" | "CONSTRUCTED")
                    || matches!(format, schema::Format::V2017B5 | schema::Format::V2017B6)
                        && value == "SCSM"
                    || attribute == "typeKind" && value == "undefined")
                {
                    return Err(Error::Invalid {
                        offset: node.offset,
                        reason: "NSD attribute type kind",
                    });
                }
            }
        }
        if node.kind == Kind::Cdc
            && node.truth("enumParameterized")
            && node.truth("typeKindParameterized")
        {
            return Err(Error::Invalid {
                offset: node.offset,
                reason: "NSD CDC parameterization modes conflict",
            });
        }
        if node.kind == Kind::LnClass
            && node.truth("isExtension")
            && node.attribute("base").is_some()
        {
            return Err(Error::Invalid {
                offset: node.offset,
                reason: "NSD LN base and extension conflict",
            });
        }
        if let Some(value) = node.attribute("minIndex") {
            value.parse::<u32>().map_err(|_| Error::Invalid {
                offset: node.offset,
                reason: "NSD array minimum index",
            })?;
        }
        if node.truth("isArray")
            && (node.attribute("sizeAttribute").is_some()
                == node.attribute("maxIndexAttribute").is_some())
        {
            return Err(Error::Invalid {
                offset: node.offset,
                reason: "NSD array needs exactly one size or maximum-index attribute",
            });
        }
        if node.kind == Kind::DataSetMemberOf
            && !matches!(node.required("cb")?, "RCB" | "LCB" | "GoCB" | "SVCB")
        {
            return Err(Error::Invalid {
                offset: node.offset,
                reason: "NSD control block kind",
            });
        }
        Ok(())
    }

    /// Schema booleans remain explicit and were validated before this semantic read.
    fn truth(&self, name: &str) -> bool {
        matches!(self.attribute(name), Some("true" | "1"))
    }
}

impl Node {
    /// Only the parent CDC can leave a child's enum or type category open.
    fn parameterizes(&self, child: &Self) -> bool {
        matches!(self.kind, Kind::Cdc | Kind::ServiceConstructedAttribute)
            && ((self.truth("enumParameterized")
                && child.attribute("typeKind") == Some("ENUMERATED"))
                || (self.truth("typeKindParameterized")
                    && matches!(child.attribute("typeKind"), Some("undefined" | "SCSM"))))
    }
}
