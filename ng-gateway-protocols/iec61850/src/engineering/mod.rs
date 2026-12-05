//! Immutable protocol-native engineering evidence shared by ingestion adapters.
//!
//! Names, ordering, declared values and array cardinalities survive compilation.
//! This model has no database IDs, SDK values, connection owner or implicit
//! activation authority. Unknown device editions are never filled from SCL.

pub mod comparison;
pub mod directory;
pub mod mapping;
mod member_relationship;
mod member_types;
pub mod namespace;
pub mod network;
pub mod observation;
mod retention;
pub mod selection;
pub mod subscription;
pub mod type_qualification;
pub mod work;

use crate::{
    engineering::observation::VariableDirectory,
    error::ProtocolError,
    mms::{
        codec::VariableDefinition,
        data::AccessResult,
        report::{
            rcb::{Kind, Triggers},
            ReportedOptions,
        },
    },
};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
};

/// A validated engineering graph; all access is borrowed and no mutator exists.
#[derive(Debug)]
pub struct Model {
    pub(crate) servers: Vec<Server>,
}

impl Model {
    /// Server model instances, with access points sharing their actual owner.
    pub fn servers(&self) -> &[Server] {
        &self.servers
    }
}

/// A server's independent protocol model, without a live network association.
#[derive(Debug)]
pub struct Server {
    /// Declared IED identity; online discovery must leave unproven identity absent.
    pub ied_name: Option<Box<str>>,
    /// Access points including resolved ServerAt aliases.
    pub access_points: Vec<AccessPoint>,
    pub logical_devices: Vec<LogicalDevice>,
    pub(crate) device_indices: Box<[usize]>,
}

impl Server {
    /// Look up the effective MMS domain without guessing a declared LD instance.
    pub fn device(&self, domain: &str) -> Option<&LogicalDevice> {
        self.device_indices
            .binary_search_by(|index| self.logical_devices[*index].domain.as_ref().cmp(domain))
            .ok()
            .map(|index| &self.logical_devices[self.device_indices[index]])
    }
}

/// Declared endpoint metadata; no automatic endpoint or security-mode choice.
#[derive(Debug)]
pub struct AccessPoint {
    pub name: Box<str>,
    pub addresses: Vec<NetworkAddress>,
}

/// One ConnectedAP in one SubNetwork, retaining all address parameters.
#[derive(Debug)]
pub struct NetworkAddress {
    pub subnetwork: Box<str>,
    pub parameters: Vec<AddressParameter>,
}

/// Exact SCL P type/value, without conflating IP and GOOSE APPID.
#[derive(Debug, PartialEq, Eq)]
pub struct AddressParameter {
    pub kind: Box<str>,
    pub value: Box<str>,
}

/// LD instance identity and its effective ACSI/MMS logical-device name.
#[derive(Debug)]
pub struct LogicalDevice {
    /// Declared ldInst only; a discovered MMS domain cannot prove this value.
    pub declared_instance: Option<Box<str>>,
    pub domain: Box<str>,
    pub logical_nodes: Vec<LogicalNode>,
    pub(crate) node_indices: Box<[usize]>,
    /// Closed native variable directory; absent on declarations and type-only observations.
    pub(crate) observed_directory: Option<VariableDirectory>,
}

impl LogicalDevice {
    /// Resolve the exact LN name in this domain using its immutable name index.
    pub fn node(&self, name: &str) -> Option<&LogicalNode> {
        self.node_indices
            .binary_search_by(|index| self.logical_nodes[*index].name.as_ref().cmp(name))
            .ok()
            .map(|index| &self.logical_nodes[self.node_indices[index]])
    }
}

/// The template-instantiated data tree of one logical node.
#[derive(Debug)]
pub struct LogicalNode {
    pub name: Box<str>,
    /// Declared LN class; an observed LN name is insufficient evidence.
    pub declared_class: Option<Box<str>>,
    pub objects: Vec<DataNode>,
    pub(crate) object_indices: Box<[usize]>,
    /// Instance values are kept separate from template defaults, including indices.
    pub instance_values: Vec<InstanceValue>,
    /// Exact complete-path order permits bounded lookup without scanning every DAI per object.
    pub(crate) instance_value_indices: Box<[usize]>,
    pub data_sets: Vec<DataSet>,
    pub reports: Vec<ReportControl>,
    pub goose: Vec<GooseControl>,
}

impl LogicalNode {
    /// Resolve a data object without a linear scan of a large LN template.
    pub fn object(&self, name: &str) -> Option<&DataNode> {
        self.object_indices
            .binary_search_by(|index| self.objects[*index].name.as_ref().cmp(name))
            .ok()
            .map(|index| &self.objects[self.object_indices[index]])
    }
}

/// Data-object/attribute evidence; arrays remain compact rather than unrolled.
#[derive(Debug)]
pub struct DataNode {
    pub name: Box<str>,
    pub kind: NodeKind,
    /// Anonymous array dimensions in native outer-to-inner order; empty denotes a scalar.
    pub array_dimensions: Box<[ArrayDimension]>,
    /// Independently observed packing of structure components.
    pub structure_packed: Option<bool>,
    /// Actual FC-specific packing and component order; a union is not a wire structure.
    pub projections: Vec<FcProjection>,
    /// Actual complete FCD reads; declaration defaults never populate this evidence.
    pub observed_reads: Vec<ObservedRead>,
    /// Present on DA; inherited by its BDA descendants.
    pub functional_constraint: Option<FunctionalConstraint>,
    /// Declared engineering value kind; observations do not establish it.
    pub value_kind: Option<ValueKind>,
    /// Declared trigger options; absence is not an all-false declaration.
    pub change_triggers: Option<ChangeTriggers>,
    pub default_values: Vec<DeclaredValue>,
    /// Declaration order or first observed order; projections retain actual wire order.
    pub children: Vec<DataNode>,
    pub(crate) child_indices: Box<[usize]>,
    pub(crate) constraint_mask: u16,
}

/// A captured access result owns its raw native value independently of SCL declarations.
#[derive(Debug)]
pub struct ObservedRead {
    pub functional_constraint: FunctionalConstraint,
    /// A remote access failure remains evidence and never becomes an absent attribute.
    pub result: AccessResult<'static>,
}

/// One compact array layer; cardinality never expands the underlying element declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArrayDimension {
    /// Established cardinality of this axis; unknown is distinct from zero elements.
    pub count: Option<u32>,
    /// Actual MMS packing; a SCL declaration cannot establish it.
    pub packed: Option<bool>,
    /// Same-template SCL count reference and its declared resolution evidence.
    pub count_reference: Option<CountReference>,
}

/// A symbolic count never becomes a runtime value or an authorization decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CountReference {
    /// Exact DA/BDA name in the same type definition as the array.
    pub name: Box<str>,
    /// Origin or unresolved condition of the retained engineering cardinality.
    pub resolution: CountResolution,
    /// Uniform declared value kind; mixed or unavailable provenance stays unknown.
    pub value_kind: Option<ValueKind>,
}

/// Evidence for a referenced cardinality, independent of live IED type verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountResolution {
    /// A template default applies to every represented instance.
    TemplateDefault,
    /// Concrete instance values cover every represented instance.
    InstanceOverride,
    /// Defaults and overrides establish the same cardinality.
    TemplateAndInstance,
    /// No value establishes the cardinality for at least one represented instance.
    MissingValue,
    /// Setting-group selection is required and cannot be inferred from this source.
    SettingGroupDependent,
    /// Indexed instances do not establish one uniform native element type.
    NonUniformInstances,
}

impl DataNode {
    /// Resolve an exact child name while preserving native structure order.
    pub fn child(&self, name: &str) -> Option<&DataNode> {
        self.child_indices
            .binary_search_by(|index| self.children[*index].name.as_ref().cmp(name))
            .ok()
            .map(|index| &self.children[self.child_indices[index]])
    }

    /// Every FC evidenced by this node, without guessing one from its display name.
    pub fn constraints(&self) -> impl Iterator<Item = FunctionalConstraint> + '_ {
        FunctionalConstraint::ALL
            .into_iter()
            .filter(|fc| self.has_constraint(*fc))
    }

    /// Test a precomputed FC projection without rescanning the subtree.
    pub fn has_constraint(&self, constraint: FunctionalConstraint) -> bool {
        self.constraint_mask & constraint.mask() != 0
    }
}

/// One observed FC projection, preserving its exact local wire component order.
#[derive(Debug)]
pub struct FcProjection {
    pub functional_constraint: FunctionalConstraint,
    /// Independent native dimensional packing for this exact FC projection.
    pub array_dimensions: Box<[ArrayDimension]>,
    pub structure_packed: Option<bool>,
    /// Indices into the semantic node's children, in this projection's wire order.
    pub child_order: Box<[usize]>,
}

/// Objects and structured data attributes are different semantic owners.
#[derive(Debug)]
pub enum NodeKind {
    DataObject {
        /// Declared CDC, absent when no declaration has established it.
        cdc: Option<Box<str>>,
        /// Declared transience, independently unknown without SCL/NSD evidence.
        transient: Option<bool>,
    },
    Structure,
    Value(ValueType),
    Enumeration {
        type_id: Box<str>,
        values: Vec<EnumValue>,
    },
}

/// Primitive evidence retains its actual origin; MMS never manufactures a SCL bType.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueType {
    /// Part 6 primitive declaration; it remains an expected representation.
    Declared(BasicType),
    /// Actual MMS primitive specification, without a semantic declaration claim.
    Observed(MmsScalar),
}

/// Exact observed MMS primitive constraints, independent of gateway coercion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmsScalar {
    Boolean,
    Signed(u8),
    Unsigned(u8),
    FloatingPoint {
        format_width: u8,
        exponent_width: u8,
    },
    BitString(i32),
    OctetString(i32),
    VisibleString(i32),
    MmsString(i32),
    UtcTime,
    BinaryTime {
        date: bool,
    },
    GeneralizedTime,
    Bcd(u8),
    ObjectIdentifier,
}

/// Exact enum ordinal and label; no inferred ordinal or enum ordering.
#[derive(Debug)]
pub struct EnumValue {
    pub ordinal: i32,
    pub label: Box<str>,
}

/// Primitive SCL type, independent of gateway SDK data types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BasicType {
    Boolean,
    Signed(u8),
    Unsigned(u8),
    Float(u8),
    DoublePosition,
    TapCommand,
    Quality,
    Timestamp,
    VisibleString(u16),
    Octets(u16),
    UnicodeString(u16),
    EntryTime,
    Check,
    ObjectReference,
    Currency,
    PhysicalCommunicationAddress,
    TriggerOptions,
    ReportOptions,
    SampledValueOptions,
    LogOptions,
    EntryId,
}

impl FromStr for BasicType {
    type Err = ProtocolError;

    /// Interpret exact declared primitive names once; no aliases or representation coercions exist.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(match value {
            "BOOLEAN" => BasicType::Boolean,
            "INT8" => BasicType::Signed(8),
            "INT16" => BasicType::Signed(16),
            "INT24" => BasicType::Signed(24),
            "INT32" => BasicType::Signed(32),
            "INT64" => BasicType::Signed(64),
            "INT128" => BasicType::Signed(128),
            "INT8U" => BasicType::Unsigned(8),
            "INT16U" => BasicType::Unsigned(16),
            "INT24U" => BasicType::Unsigned(24),
            "INT32U" => BasicType::Unsigned(32),
            "FLOAT32" => BasicType::Float(32),
            "FLOAT64" => BasicType::Float(64),
            "Dbpos" => BasicType::DoublePosition,
            "Tcmd" => BasicType::TapCommand,
            "Quality" => BasicType::Quality,
            "Timestamp" => BasicType::Timestamp,
            "VisString32" => BasicType::VisibleString(32),
            "VisString64" => BasicType::VisibleString(64),
            "VisString65" => BasicType::VisibleString(65),
            "VisString129" => BasicType::VisibleString(129),
            "VisString255" => BasicType::VisibleString(255),
            "Octet6" => BasicType::Octets(6),
            "Octet16" => BasicType::Octets(16),
            "Octet64" => BasicType::Octets(64),
            "Unicode255" => BasicType::UnicodeString(255),
            "EntryTime" => BasicType::EntryTime,
            "Check" => BasicType::Check,
            "ObjRef" => BasicType::ObjectReference,
            "Currency" => BasicType::Currency,
            "PhyComAddr" => BasicType::PhysicalCommunicationAddress,
            "TrgOps" => BasicType::TriggerOptions,
            "OptFlds" => BasicType::ReportOptions,
            "SvOptFlds" => BasicType::SampledValueOptions,
            "LogOptFlds" => BasicType::LogOptions,
            "EntryID" => BasicType::EntryId,
            _ => return Err(ProtocolError::InvalidValue("declared basic data type")),
        })
    }
}

/// Exact supported Functional Constraints; parsing is case-sensitive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FunctionalConstraint {
    St,
    Mx,
    Co,
    Sp,
    Sg,
    Se,
    Sv,
    Cf,
    Dc,
    Ex,
    Sr,
    Bl,
    Or,
}

impl FunctionalConstraint {
    /// Complete supported FC vocabulary in stable protocol order.
    pub const ALL: [Self; 13] = [
        Self::St,
        Self::Mx,
        Self::Co,
        Self::Sp,
        Self::Sg,
        Self::Se,
        Self::Sv,
        Self::Cf,
        Self::Dc,
        Self::Ex,
        Self::Sr,
        Self::Bl,
        Self::Or,
    ];
    pub(crate) fn mask(self) -> u16 {
        1 << self as u8
    }
}

impl Display for FunctionalConstraint {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str(match self {
            Self::St => "ST",
            Self::Mx => "MX",
            Self::Co => "CO",
            Self::Sp => "SP",
            Self::Sg => "SG",
            Self::Se => "SE",
            Self::Sv => "SV",
            Self::Cf => "CF",
            Self::Dc => "DC",
            Self::Ex => "EX",
            Self::Sr => "SR",
            Self::Bl => "BL",
            Self::Or => "OR",
        })
    }
}

/// An unknown constraint cannot be projected into a known control/data class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown IEC 61850 Functional Constraint")]
pub struct UnknownFunctionalConstraint;

impl FromStr for FunctionalConstraint {
    type Err = UnknownFunctionalConstraint;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "ST" => Ok(Self::St),
            "MX" => Ok(Self::Mx),
            "CO" => Ok(Self::Co),
            "SP" => Ok(Self::Sp),
            "SG" => Ok(Self::Sg),
            "SE" => Ok(Self::Se),
            "SV" => Ok(Self::Sv),
            "CF" => Ok(Self::Cf),
            "DC" => Ok(Self::Dc),
            "EX" => Ok(Self::Ex),
            "SR" => Ok(Self::Sr),
            "BL" => Ok(Self::Bl),
            "OR" => Ok(Self::Or),
            _ => Err(UnknownFunctionalConstraint),
        }
    }
}

/// Default or override value with its actual optional setting-group identity.
#[derive(Debug, PartialEq, Eq)]
pub struct DeclaredValue {
    pub setting_group: Option<u32>,
    pub lexical: Box<str>,
}

/// A named component followed by explicit outer-to-inner array indices.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PathComponent {
    pub name: Box<str>,
    /// Empty selects the whole named declaration; a prefix selects a remaining subarray.
    pub indices: Vec<u32>,
}

/// Values at one concrete instance path; no overwrite of template evidence.
#[derive(Debug)]
pub struct InstanceValue {
    pub path: Vec<PathComponent>,
    pub values: Vec<DeclaredValue>,
    pub value_kind: Option<ValueKind>,
    pub short_address: Option<Box<str>>,
}

/// SCL engineering value provenance; this is not runtime write authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    Specification,
    Configuration,
    ReadOnly,
    Set,
}

impl Display for ValueKind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str(match self {
            Self::Specification => "Spec",
            Self::Configuration => "Conf",
            Self::ReadOnly => "RO",
            Self::Set => "Set",
        })
    }
}

/// DA trigger declarations inherited by its structured BDA children.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChangeTriggers {
    pub data_change: bool,
    pub quality_change: bool,
    pub data_update: bool,
}

/// Ordered FCDA/FCD membership; repeated members are preserved.
#[derive(Debug)]
pub struct DataSet {
    pub name: Box<str>,
    pub members: Vec<DataSetMember>,
    /// Actual MMS deletability; a SCL declaration cannot prove this live property.
    pub observed_deletable: Option<bool>,
}

/// One ordered native data-set slot, preserving the complete MMS name and access tree.
#[derive(Debug)]
pub struct DataSetMember {
    pub variable: VariableDefinition<'static>,
}

/// Exact report instance with source-qualified evidence and an explicit data-set owner.
#[derive(Debug)]
pub struct ReportControl {
    pub name: Box<str>,
    pub kind: Kind,
    /// None is an unconfigured report; cross-LN/domain references retain their actual owner.
    pub data_set: Option<ReportDataSet>,
    /// Optional in a declaration; an observed empty RptID remains an actual empty value.
    pub report_id: Option<Box<str>>,
    pub evidence: ReportEvidence,
    pub conf_rev: u32,
    pub buffer_time_ms: u32,
    pub integrity_period_ms: u32,
    pub triggers: ReportTriggers,
    pub options: ReportOptions,
}

/// Data-set identity is independent of the RCB's LN owner.
#[derive(Debug)]
pub struct ReportDataSet {
    pub domain: Box<str>,
    pub logical_node: Box<str>,
    pub name: Box<str>,
}

/// Declaration allocation and actual state are different kinds of evidence.
#[derive(Debug)]
pub enum ReportEvidence {
    Declared {
        template_name: Box<str>,
        instance_number: Option<u32>,
        client: Option<DeclaredReportClient>,
    },
    Observed(ObservedReportState),
}

/// Actual diagnostics never authorize reservation, enablement or ownership transfer.
#[derive(Debug)]
pub struct ObservedReportState {
    pub reported_options: ReportedOptions,
    pub reported_triggers: Triggers,
    pub enabled: bool,
    pub reservation: Option<bool>,
    pub sequence_number: u16,
    pub general_interrogation: bool,
    pub purge_buffer: Option<bool>,
    pub entry_id: Option<Box<[u8]>>,
    pub time_of_entry: Option<[u8; 6]>,
    pub reservation_time_seconds: Option<i16>,
    pub owner: Option<Box<[u8]>>,
}

/// ClientLN engineering allocation, distinct from an online RCB Owner value.
#[derive(Debug)]
pub struct DeclaredReportClient {
    pub ied_name: Box<str>,
    pub access_point: Option<Box<str>>,
    pub logical_device_instance: Box<str>,
    pub logical_node: Box<str>,
}

/// Optional schema choices stay absent when the selected Part 6 format omits them.
#[derive(Debug, PartialEq, Eq)]
pub struct ReportTriggers {
    pub data_change: bool,
    pub quality_change: bool,
    pub data_update: bool,
    pub integrity: bool,
    pub general_interrogation: Option<bool>,
}

/// Source report options; absent declaration choices remain unknown.
#[derive(Debug, PartialEq, Eq)]
pub struct ReportOptions {
    pub sequence_number: bool,
    pub report_time_stamp: bool,
    pub reason_for_inclusion: bool,
    pub data_set_name: bool,
    pub data_reference: bool,
    pub entry_id: bool,
    pub conf_rev: bool,
    pub buffer_overflow: Option<bool>,
}

/// GOOSE publishing declaration and optional engineered network binding.
#[derive(Debug)]
pub struct GooseControl {
    pub name: Box<str>,
    /// SCL appID is the GoID string, distinct from the Ethernet APPID integer.
    pub go_id: Box<str>,
    pub conf_rev: Option<u32>,
    pub data_set: Option<usize>,
    pub security: Option<GooseSecurity>,
    pub fixed_offsets: Option<bool>,
    pub addresses: Vec<GooseAddress>,
}

/// A signed stream declaration cannot silently become an unsigned subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GooseSecurity {
    None,
    Signature,
    SignatureAndEncryption,
}

/// GSE relationships are checked before this binding is returned.
#[derive(Debug)]
pub struct GooseAddress {
    pub access_point: Box<str>,
    pub subnetwork: Box<str>,
    pub parameters: Vec<AddressParameter>,
    /// Exact decimal milliseconds, including fractional values without rounding.
    pub minimum_time_ms: Option<Box<str>>,
    pub maximum_time_ms: Option<Box<str>>,
}
