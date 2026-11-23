//! Bounded read-only comparison of declared and observed immutable protocol evidence.
//!
//! Agreement is limited to the inspected fact. It is neither IEC conformance,
//! inferred device identity/Edition nor authorization to activate or write.

use super::{
    BasicType, DataNode, DataSet, EnumValue, FunctionalConstraint, LogicalNode, MmsScalar,
    NodeKind, ReportControl, Server, ValueType,
};
use crate::mms::{
    alternate::{AlternateAccess, Selection},
    codec::{ObjectName, VariableDefinition},
};
use std::{collections::BTreeMap, mem::size_of};

/// Two explicit source roles and exact effective domain names.
#[derive(Clone, Copy)]
pub struct Input<'a> {
    pub declaration: &'a Server,
    pub observation: &'a Server,
    pub domains: &'a [&'a str],
    /// Exact captured applicability, positionally bound to each selected domain.
    pub mappings: &'a [Option<super::mapping::Rules>],
}

/// Independent retained-descriptor, byte and semantic-work bounds.
#[derive(Clone, Copy)]
pub struct Limits {
    pub max_items: usize,
    pub max_bytes: usize,
    pub max_work: usize,
    pub max_depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_items: 1_000_000,
            max_bytes: 16 * 1024 * 1024,
            max_work: 4 * 1024 * 1024,
            max_depth: 64,
        }
    }
}

/// No partial comparison is returned after invalid selection or exhausted admission.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid engineering comparison: {0}")]
    Invalid(&'static str),
    #[error("engineering comparison exceeds {0}")]
    Limit(Limit),
    #[error("engineering comparison allocation failed")]
    Allocation,
    #[error("engineering comparison cancelled")]
    Cancelled,
    #[error("engineering comparison deadline expired")]
    Deadline,
}

/// Exhausted native comparison boundary before the next operation or allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Limit {
    /// Count of retained descriptors.
    #[error("descriptors")]
    Descriptors,
    /// Count ceiling prevented the next result allocation.
    #[error("result capacity")]
    Results,
    /// Comparison scratch byte ceiling.
    #[error("bytes")]
    ScratchBytes,
    /// Cumulative semantic work ceiling.
    #[error("work")]
    Work,
    /// Recursion of native alternate-access evidence.
    #[error("native access depth")]
    NativeAccessDepth,
    /// Depth of the exact compared declaration path.
    #[error("path depth")]
    PathDepth,
}

/// Distinct evidence outcomes; unknown facts cannot become agreement by inference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Agreement,
    Conflict,
    DeclaredOnly,
    ObservedOnly,
    Unknown,
}

/// Concrete compared fact, independently of the outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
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

/// Exact semantic owner; paths are never delimiter-joined or array-expanded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location<'a> {
    pub domain: &'a str,
    pub logical_node: Option<&'a str>,
    pub functional_constraint: Option<FunctionalConstraint>,
    pub path: Box<[&'a str]>,
    /// Ordered slot, including duplicates; absent for field and named-owner facets.
    pub member_index: Option<usize>,
}

/// Original typed facts remain borrowed from their independently retained source models.
#[derive(Clone, Copy)]
pub enum Evidence<'a> {
    Field(&'a DataNode),
    DataSet(&'a DataSet),
    Report(&'a ReportControl),
    Member(&'a VariableDefinition<'static>),
    Text(Option<&'a str>),
    Count(Option<usize>),
}

/// One bounded finding carries both original facts; no model is overwritten.
pub struct Finding<'a> {
    pub location: Location<'a>,
    pub status: Status,
    pub reason: Reason,
    pub declaration: Option<Evidence<'a>>,
    pub observation: Option<Evidence<'a>>,
}

/// Complete bounded diagnostics in deterministic domain/LN/FC/native-name order.
pub struct Comparison<'a> {
    findings: Vec<Finding<'a>>,
}

/// Logical admissions include index nodes, temporary path copies and result capacity.
struct Budget<'check> {
    checkpoint: &'check mut dyn FnMut() -> Result<(), Error>,
    limits: Limits,
    items: usize,
    bytes: usize,
    work: usize,
}

impl Budget<'_> {
    fn work(&mut self, value: usize) -> Result<(), Error> {
        (self.checkpoint)()?;
        self.work = self
            .work
            .checked_add(value)
            .filter(|n| *n <= self.limits.max_work)
            .ok_or(Error::Limit(Limit::Work))?;
        Ok(())
    }
    fn admit<T>(&mut self, count: usize) -> Result<(), Error> {
        self.items = self
            .items
            .checked_add(count)
            .filter(|n| *n <= self.limits.max_items)
            .ok_or(Error::Limit(Limit::Descriptors))?;
        self.bytes = self
            .bytes
            .checked_add(
                count
                    .checked_mul(size_of::<T>())
                    .ok_or(Error::Limit(Limit::ScratchBytes))?,
            )
            .filter(|n| *n <= self.limits.max_bytes)
            .ok_or(Error::Limit(Limit::ScratchBytes))?;
        Ok(())
    }
    fn path<'a>(&mut self, path: &[&'a str]) -> Result<Box<[&'a str]>, Error> {
        self.admit::<&str>(path.len())?;
        let mut value = Vec::new();
        value
            .try_reserve_exact(path.len())
            .map_err(|_| Error::Allocation)?;
        value.extend_from_slice(path);
        Ok(value.into_boxed_slice())
    }
    /// Charge complete recursive native selectors before structural equality traverses them.
    fn variable(&mut self, value: &VariableDefinition<'_>) -> Result<(), Error> {
        match &value.name {
            ObjectName::Domain { domain, item } => self.work(domain.len() + item.len() + 1)?,
            ObjectName::Vmd(item) | ObjectName::Association(item) => self.work(item.len() + 1)?,
        }
        if let Some(access) = &value.alternate_access {
            self.access(access, 1)?;
        }
        Ok(())
    }
    fn access(&mut self, value: &AlternateAccess<'_>, depth: usize) -> Result<(), Error> {
        if depth > self.limits.max_depth {
            return Err(Error::Limit(Limit::NativeAccessDepth));
        }
        if value.entries.is_empty() {
            return Err(Error::Invalid("empty native access"));
        }
        self.work(value.entries.len())?;
        for entry in &value.entries {
            if let Some(name) = &entry.component_name {
                self.work(name.len())?;
            }
            if let Selection::Component(name) = &entry.selection {
                self.work(name.len())?;
            }
            if let Some(nested) = &entry.nested {
                self.access(nested, depth + 1)?;
            }
        }
        Ok(())
    }
    fn finding<'a>(
        &mut self,
        findings: &mut Vec<Finding<'a>>,
        finding: Finding<'a>,
    ) -> Result<(), Error> {
        if findings.len() == findings.capacity() {
            let capacity = if findings.capacity() == 0 {
                4
            } else {
                findings
                    .capacity()
                    .checked_mul(2)
                    .ok_or(Error::Limit(Limit::Results))?
            };
            self.admit::<Finding<'_>>(capacity - findings.capacity())?;
            findings
                .try_reserve_exact(capacity - findings.len())
                .map_err(|_| Error::Allocation)?;
        }
        findings.push(finding);
        Ok(())
    }
}

/// Keys retain separate identity components and a compact borrowed native path.
type Key<'a> = (&'a str, &'a str, u8, Box<[&'a str]>);
type Pair<'a> = (Option<&'a DataNode>, Option<&'a DataNode>);

impl<'a> Comparison<'a> {
    /// Compare selected effective domains, never inferred IED names or Editions.
    /// The caller's nonblocking checkpoint fences every admitted traversal unit;
    /// cancellation or expiry returns no partial findings.
    pub fn new(
        input: Input<'a>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Self, Error> {
        checkpoint()?;
        if limits.max_items == 0
            || limits.max_bytes == 0
            || limits.max_work == 0
            || !(1..=64).contains(&limits.max_depth)
            || input.domains.is_empty()
            || input.domains.len() > 65536
            || input.mappings.len() != input.domains.len()
        {
            return Err(Error::Invalid("selection or limits"));
        }
        if input.declaration.ied_name.is_none()
            || input.observation.ied_name.is_some()
            || !input.observation.access_points.is_empty()
        {
            return Err(Error::Invalid("declaration and observation roles"));
        }
        let mut budget = Budget {
            checkpoint,
            limits,
            items: 0,
            bytes: 0,
            work: 0,
        };
        let mut domains = BTreeMap::new();
        for (domain, mapping) in input.domains.iter().zip(input.mappings) {
            budget.work(domain.len() + 1)?;
            if domain.is_empty()
                || domain.len() > 255
                || !domain
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || domains.contains_key(domain)
            {
                return Err(Error::Invalid("exact selected domain"));
            }
            if input.declaration.device(domain).is_none()
                && input.observation.device(domain).is_none()
            {
                return Err(Error::Invalid("domain absent from both sources"));
            }
            if mapping.is_some() && input.observation.device(domain).is_none() {
                return Err(Error::Invalid(
                    "mapping requires its captured observed domain",
                ));
            }
            budget.admit::<(&str, Option<super::mapping::Rules>)>(4)?;
            domains.insert(*domain, *mapping);
        }
        let mut fields = BTreeMap::new();
        for (side, server) in [(false, input.declaration), (true, input.observation)] {
            for domain in domains.keys() {
                if let Some(device) = server.device(domain) {
                    for node in &device.logical_nodes {
                        for object in &node.objects {
                            for fc in object.constraints() {
                                Indexer {
                                    fields: &mut fields,
                                    budget: &mut budget,
                                    path: Vec::new(),
                                }
                                .index(domain, &node.name, fc, object, side, 0)?;
                            }
                        }
                    }
                }
            }
        }
        let mut findings = Vec::new();
        for ((domain, node, fc, path), (declared, observed)) in fields {
            budget.work(1)?;
            if let Some(DataNode {
                kind: NodeKind::Enumeration { values, .. },
                ..
            }) = declared
            {
                budget.work(values.len())?;
            }
            if let (Some(left), Some(right)) = (declared, observed) {
                budget.work(left.array_dimensions.len() + right.array_dimensions.len())?;
            }
            let constraint = FunctionalConstraint::ALL
                .into_iter()
                .find(|value| *value as u8 == fc)
                .ok_or(Error::Invalid("FC index"))?;
            let status = match (declared, observed) {
                (Some(left), Some(right)) => representation(left, right, domains[domain]),
                (Some(_), None) => Status::DeclaredOnly,
                (None, Some(_)) => Status::ObservedOnly,
                _ => return Err(Error::Invalid("empty field pair")),
            };
            let reason = if status == Status::DeclaredOnly || status == Status::ObservedOnly {
                Reason::Presence
            } else {
                Reason::Representation
            };
            let fact_path = budget.path(&path)?;
            budget.finding(
                &mut findings,
                Finding {
                    location: Location {
                        domain,
                        logical_node: Some(node),
                        functional_constraint: Some(constraint),
                        path: fact_path,
                        member_index: None,
                    },
                    status,
                    reason,
                    declaration: declared.map(Evidence::Field),
                    observation: observed.map(Evidence::Field),
                },
            )?;
            if let (Some(left), Some(right)) = (declared, observed) {
                for (reason, status) in field_facts(left, right, constraint) {
                    budget.work(1)?;
                    let location = Location {
                        domain,
                        logical_node: Some(node),
                        functional_constraint: Some(constraint),
                        path: budget.path(&path)?,
                        member_index: None,
                    };
                    budget.finding(
                        &mut findings,
                        Finding {
                            location,
                            status,
                            reason,
                            declaration: Some(Evidence::Field(left)),
                            observation: Some(Evidence::Field(right)),
                        },
                    )?;
                }
            }
        }
        for domain in domains.keys() {
            identity(input, domain, &mut findings, &mut budget)?;
            named(input, domain, &mut findings, &mut budget)?;
        }
        (budget.checkpoint)()?;
        Ok(Self { findings })
    }

    /// Ordered complete findings; pagination remains an application concern.
    pub fn findings(&self) -> &[Finding<'a>] {
        &self.findings
    }
}

/// One source traversal owns its temporary path and cumulative index admission.
struct Indexer<'model, 'work, 'check> {
    fields: &'work mut BTreeMap<Key<'model>, Pair<'model>>,
    budget: &'work mut Budget<'check>,
    path: Vec<&'model str>,
}
impl<'model> Indexer<'model, '_, '_> {
    /// Anonymous dimensions consume the same complete depth bound as component names.
    fn index(
        &mut self,
        domain: &'model str,
        logical_node: &'model str,
        fc: FunctionalConstraint,
        node: &'model DataNode,
        observed: bool,
        depth: usize,
    ) -> Result<(), Error> {
        self.budget.work(node.name.len() + 1)?;
        let depth = depth
            .checked_add(node.array_dimensions.len() + 1)
            .filter(|depth| *depth <= self.budget.limits.max_depth)
            .ok_or(Error::Limit(Limit::PathDepth))?;
        self.budget.admit::<&str>(1)?;
        self.path
            .try_reserve_exact(1)
            .map_err(|_| Error::Allocation)?;
        self.path.push(&node.name);
        let key = (
            domain,
            logical_node,
            fc as u8,
            self.budget.path(&self.path)?,
        );
        if let Some(pair) = self.fields.get_mut(&key) {
            let slot = if observed { &mut pair.1 } else { &mut pair.0 };
            if slot.is_some() {
                return Err(Error::Invalid("duplicate native field"));
            }
            *slot = Some(node);
        } else {
            self.budget.admit::<(Key<'_>, Pair<'_>, usize)>(2)?;
            self.fields.insert(
                key,
                if observed {
                    (None, Some(node))
                } else {
                    (Some(node), None)
                },
            );
        }
        for child in node
            .children
            .iter()
            .filter(|child| child.has_constraint(fc))
        {
            self.index(domain, logical_node, fc, child, observed, depth)?;
        }
        self.path.pop();
        Ok(())
    }
}

/// Cardinality is independently compared per anonymous axis; SCL packing stays unknown.
fn dimensions(left: &DataNode, right: &DataNode) -> Status {
    if left.array_dimensions.len() != right.array_dimensions.len() {
        return Status::Conflict;
    }
    let mut status = Status::Agreement;
    for (left, right) in left.array_dimensions.iter().zip(&right.array_dimensions) {
        match (left.count, right.count) {
            (Some(left), Some(right)) if left != right => return Status::Conflict,
            (None, _) | (_, None) => status = Status::Unknown,
            _ => {}
        }
    }
    status
}

/// Only exact supported representation rules produce agreement, never semantic nameplate claims.
fn representation(
    left: &DataNode,
    right: &DataNode,
    mapping: Option<super::mapping::Rules>,
) -> Status {
    match (&left.kind, &right.kind) {
        (
            NodeKind::Value(ValueType::Declared(BasicType::PhysicalCommunicationAddress)),
            NodeKind::Structure,
        ) => Status::Unknown,
        (
            NodeKind::DataObject { .. } | NodeKind::Structure,
            NodeKind::DataObject { .. } | NodeKind::Structure,
        ) => Status::Agreement,
        (NodeKind::Enumeration { values, .. }, NodeKind::Value(ValueType::Observed(observed))) => {
            enumeration(values, *observed)
        }
        (
            NodeKind::Value(ValueType::Declared(declared)),
            NodeKind::Value(ValueType::Observed(observed)),
        ) => scalar(*declared, *observed, mapping),
        (
            NodeKind::Value(_) | NodeKind::Enumeration { .. },
            NodeKind::DataObject { .. } | NodeKind::Structure,
        )
        | (
            NodeKind::DataObject { .. } | NodeKind::Structure,
            NodeKind::Value(_) | NodeKind::Enumeration { .. },
        ) => Status::Conflict,
        _ => Status::Unknown,
    }
}

/// Integer width establishes ordinal representability, never enum labels or supported values.
pub(super) fn enumeration(values: &[EnumValue], observed: MmsScalar) -> Status {
    let MmsScalar::Signed(width) = observed else {
        return Status::Conflict;
    };
    if width == 0 {
        return Status::Unknown;
    }
    if width >= 32
        || values.iter().all(|value| {
            let maximum = (1_i64 << (width - 1)) - 1;
            i64::from(value.ordinal) >= -maximum - 1 && i64::from(value.ordinal) <= maximum
        })
    {
        Status::Agreement
    } else {
        Status::Conflict
    }
}

/// Orthogonal facets never mask each other's conflicts or unobservable semantics.
fn field_facts(
    left: &DataNode,
    right: &DataNode,
    fc: FunctionalConstraint,
) -> impl Iterator<Item = (Reason, Status)> {
    let mut facts = [None; 9];
    facts[8] = Some((Reason::AccessRights, Status::Unknown));
    if !left.array_dimensions.is_empty() || !right.array_dimensions.is_empty() {
        facts[0] = Some((Reason::ArrayDimensions, dimensions(left, right)));
        facts[1] = Some((Reason::ArrayPacking, Status::Unknown));
    }
    if right.structure_packed.is_some()
        || right.projections.iter().any(|projection| {
            projection.functional_constraint == fc && projection.structure_packed.is_some()
        })
    {
        facts[2] = Some((Reason::StructurePacking, Status::Unknown));
    }
    match &left.kind {
        NodeKind::DataObject { cdc, transient } => {
            if cdc.is_some() {
                facts[3] = Some((Reason::DataObjectCdc, Status::Unknown));
            }
            if transient.is_some() {
                facts[4] = Some((Reason::Transience, Status::Unknown));
            }
        }
        NodeKind::Enumeration { .. } => {
            facts[3] = Some((Reason::EnumerationLabels, Status::Unknown));
        }
        _ => {}
    }
    if left.value_kind.is_some() {
        facts[5] = Some((Reason::ValueKind, Status::Unknown));
    }
    if left.change_triggers.is_some() {
        facts[6] = Some((Reason::ChangeTriggers, Status::Unknown));
    }
    if !left.default_values.is_empty() {
        facts[7] = Some((Reason::DefaultValues, Status::Unknown));
    }
    facts.into_iter().flatten()
}

/// Preserve type constraints; unsupported semantic mappings remain explicitly unknown.
pub(super) fn scalar(
    declared: BasicType,
    observed: MmsScalar,
    mapping: Option<super::mapping::Rules>,
) -> Status {
    let same = match declared {
        BasicType::Boolean => observed == MmsScalar::Boolean,
        BasicType::Signed(width) => observed == MmsScalar::Signed(width),
        BasicType::Unsigned(width) => observed == MmsScalar::Unsigned(width),
        BasicType::Float(32) => {
            observed
                == MmsScalar::FloatingPoint {
                    format_width: 32,
                    exponent_width: 8,
                }
        }
        BasicType::Float(64) => {
            observed
                == MmsScalar::FloatingPoint {
                    format_width: 64,
                    exponent_width: 11,
                }
        }
        BasicType::Timestamp => observed == MmsScalar::UtcTime,
        BasicType::Quality => {
            if observed == MmsScalar::BitString(13) {
                return Status::Unknown;
            }
            observed == MmsScalar::BitString(-13)
        }
        BasicType::DoublePosition | BasicType::TapCommand => {
            if observed == MmsScalar::BitString(-2) {
                return Status::Unknown;
            }
            observed == MmsScalar::BitString(2)
        }
        BasicType::VisibleString(maximum) => {
            if observed == MmsScalar::VisibleString(i32::from(maximum)) {
                return Status::Unknown;
            }
            observed == MmsScalar::VisibleString(-i32::from(maximum))
        }
        BasicType::ObjectReference => match mapping {
            Some(super::mapping::Rules::Iec81Edition2) => {
                observed == MmsScalar::VisibleString(-129)
            }
            None => return Status::Unknown,
        },
        BasicType::Octets(maximum) => {
            // Part 6 octet names alone do not establish fixed versus bounded MMS length.
            if matches!(observed, MmsScalar::OctetString(length) if length.unsigned_abs() == u32::from(maximum))
            {
                return Status::Unknown;
            }
            false
        }
        BasicType::UnicodeString(maximum) => {
            if observed == MmsScalar::MmsString(i32::from(maximum)) {
                return Status::Unknown;
            }
            observed == MmsScalar::MmsString(-i32::from(maximum))
        }
        _ => return Status::Unknown,
    };
    if same {
        Status::Agreement
    } else {
        Status::Conflict
    }
}

/// Unobservable identity facts are retained as such, without turning LN text into its class.
fn identity<'a>(
    input: Input<'a>,
    domain: &'a str,
    findings: &mut Vec<Finding<'a>>,
    budget: &mut Budget<'_>,
) -> Result<(), Error> {
    budget.work(1)?;
    let declared_device = input.declaration.device(domain);
    let observed_device = input.observation.device(domain);
    budget.finding(
        findings,
        Finding {
            location: Location {
                domain,
                logical_node: None,
                functional_constraint: None,
                path: Box::default(),
                member_index: None,
            },
            status: match (declared_device, observed_device) {
                (Some(_), Some(_)) => Status::Agreement,
                (Some(_), None) => Status::DeclaredOnly,
                (None, Some(_)) => Status::ObservedOnly,
                _ => return Err(Error::Invalid("absent selected domain")),
            },
            reason: Reason::Presence,
            declaration: declared_device.map(|_| Evidence::Text(Some(domain))),
            observation: observed_device.map(|_| Evidence::Text(Some(domain))),
        },
    )?;
    budget.finding(
        findings,
        Finding {
            location: Location {
                domain,
                logical_node: None,
                functional_constraint: None,
                path: Box::default(),
                member_index: None,
            },
            status: Status::Unknown,
            reason: Reason::DeviceEdition,
            declaration: Some(Evidence::Text(None)),
            observation: Some(Evidence::Text(None)),
        },
    )?;
    budget.finding(
        findings,
        Finding {
            location: Location {
                domain,
                logical_node: None,
                functional_constraint: None,
                path: Box::default(),
                member_index: None,
            },
            status: Status::Unknown,
            reason: Reason::IedName,
            declaration: Some(Evidence::Text(input.declaration.ied_name.as_deref())),
            observation: Some(Evidence::Text(input.observation.ied_name.as_deref())),
        },
    )?;
    let mut nodes: BTreeMap<&str, LogicalPair<'_>> = BTreeMap::new();
    for (observed, device) in [(false, declared_device), (true, observed_device)] {
        if let Some(device) = device {
            for node in &device.logical_nodes {
                budget.work(node.name.len() + 1)?;
                if let Some(pair) = nodes.get_mut(node.name.as_ref()) {
                    let slot = if observed { &mut pair.1 } else { &mut pair.0 };
                    if slot.is_some() {
                        return Err(Error::Invalid("duplicate native LN"));
                    }
                    *slot = Some(node);
                } else {
                    budget.admit::<(&str, LogicalPair<'_>, usize)>(2)?;
                    nodes.insert(
                        node.name.as_ref(),
                        if observed {
                            (None, Some(node))
                        } else {
                            (Some(node), None)
                        },
                    );
                }
            }
        }
    }
    for (name, (left, right)) in nodes {
        budget.finding(
            findings,
            Finding {
                location: Location {
                    domain,
                    logical_node: Some(name),
                    functional_constraint: None,
                    path: Box::default(),
                    member_index: None,
                },
                status: match (left, right) {
                    (Some(_), Some(_)) => Status::Agreement,
                    (Some(_), None) => Status::DeclaredOnly,
                    (None, Some(_)) => Status::ObservedOnly,
                    _ => return Err(Error::Invalid("empty LN pair")),
                },
                reason: Reason::Presence,
                declaration: left.map(|_| Evidence::Text(Some(name))),
                observation: right.map(|_| Evidence::Text(Some(name))),
            },
        )?;
        budget.finding(
            findings,
            Finding {
                location: Location {
                    domain,
                    logical_node: Some(name),
                    functional_constraint: None,
                    path: Box::default(),
                    member_index: None,
                },
                status: Status::Unknown,
                reason: Reason::LogicalNodeClass,
                declaration: left.map(|node| Evidence::Text(node.declared_class.as_deref())),
                observation: right.map(|node| Evidence::Text(node.declared_class.as_deref())),
            },
        )?;
        if let Some(node) = left.filter(|node| !node.instance_values.is_empty()) {
            budget.finding(
                findings,
                Finding {
                    location: Location {
                        domain,
                        logical_node: Some(name),
                        functional_constraint: None,
                        path: Box::default(),
                        member_index: None,
                    },
                    status: Status::Unknown,
                    reason: Reason::InstanceValues,
                    declaration: Some(Evidence::Count(Some(node.instance_values.len()))),
                    observation: right.map(|_| Evidence::Count(None)),
                },
            )?;
        }
    }
    Ok(())
}

type LogicalPair<'a> = (Option<&'a LogicalNode>, Option<&'a LogicalNode>);

/// Bounded borrowed named-object index shared by both evidence roles.
type NamedKey<'a> = (&'a str, &'a str, u8);
type NamedPair<'a> = (Option<Named<'a>>, Option<Named<'a>>);

/// One exact named owner preserves complete original evidence without indexing by display text.
#[derive(Clone, Copy)]
enum Named<'a> {
    DataSet(&'a DataSet),
    Report(&'a ReportControl),
}

/// Build each domain's bounded name index once; no per-item scan of a large LN directory.
fn named<'a>(
    input: Input<'a>,
    domain: &'a str,
    findings: &mut Vec<Finding<'a>>,
    budget: &mut Budget<'_>,
) -> Result<(), Error> {
    let mut names: BTreeMap<NamedKey<'a>, NamedPair<'a>> = BTreeMap::new();
    for (observed, server) in [(false, input.declaration), (true, input.observation)] {
        if let Some(device) = server.device(domain) {
            for node in &device.logical_nodes {
                for (name, kind, item) in node
                    .data_sets
                    .iter()
                    .map(|value| (value.name.as_ref(), 0, Named::DataSet(value)))
                    .chain(
                        node.reports
                            .iter()
                            .map(|value| (value.name.as_ref(), 1, Named::Report(value))),
                    )
                {
                    budget.work(node.name.len() + name.len() + 1)?;
                    let key = (node.name.as_ref(), name, kind);
                    if let Some(pair) = names.get_mut(&key) {
                        let slot = if observed { &mut pair.1 } else { &mut pair.0 };
                        if slot.is_some() {
                            return Err(Error::Invalid("duplicate named owner"));
                        }
                        *slot = Some(item);
                    } else {
                        budget.admit::<(
                            (&str, &str, u8),
                            (Option<Named<'_>>, Option<Named<'_>>),
                            usize,
                        )>(2)?;
                        names.insert(
                            key,
                            if observed {
                                (None, Some(item))
                            } else {
                                (Some(item), None)
                            },
                        );
                    }
                }
            }
        }
    }
    for ((logical_node, name, _), (left, right)) in names {
        let evidence = |value| match value {
            Named::DataSet(value) => Evidence::DataSet(value),
            Named::Report(value) => Evidence::Report(value),
        };
        let fact = |budget: &mut Budget<'_>,
                    findings: &mut Vec<Finding<'a>>,
                    reason,
                    status|
         -> Result<(), Error> {
            let path = budget.path(&[name])?;
            budget.finding(
                findings,
                Finding {
                    location: Location {
                        domain,
                        logical_node: Some(logical_node),
                        functional_constraint: None,
                        path,
                        member_index: None,
                    },
                    status,
                    reason,
                    declaration: left.map(evidence),
                    observation: right.map(evidence),
                },
            )
        };
        match (left, right) {
            (Some(Named::DataSet(left)), Some(Named::DataSet(right))) => {
                for member in left.members.iter().chain(&right.members) {
                    budget.variable(&member.variable)?;
                }
                let equal = left
                    .members
                    .iter()
                    .map(|member| &member.variable)
                    .eq(right.members.iter().map(|member| &member.variable));
                fact(
                    budget,
                    findings,
                    Reason::OrderedMembers,
                    if equal {
                        Status::Agreement
                    } else {
                        Status::Conflict
                    },
                )?;
                for index in 0..left.members.len().max(right.members.len()) {
                    let declared = left.members.get(index).map(|member| &member.variable);
                    let observed = right.members.get(index).map(|member| &member.variable);
                    let status = match (declared, observed) {
                        (Some(left), Some(right)) if left == right => Status::Agreement,
                        (Some(_), Some(_)) => Status::Conflict,
                        (Some(_), None) => Status::DeclaredOnly,
                        (None, Some(_)) => Status::ObservedOnly,
                        _ => return Err(Error::Invalid("empty ordered slot")),
                    };
                    let path = budget.path(&[name])?;
                    budget.finding(
                        findings,
                        Finding {
                            location: Location {
                                domain,
                                logical_node: Some(logical_node),
                                functional_constraint: None,
                                path,
                                member_index: Some(index),
                            },
                            status,
                            reason: Reason::Member,
                            declaration: declared.map(Evidence::Member),
                            observation: observed.map(Evidence::Member),
                        },
                    )?;
                }
            }
            (Some(Named::Report(left)), Some(Named::Report(right))) => {
                budget.work(9)?;
                for report in [left, right] {
                    if let Some(id) = &report.report_id {
                        budget.work(id.len())?;
                    }
                    if let Some(list) = &report.data_set {
                        budget
                            .work(list.domain.len() + list.logical_node.len() + list.name.len())?;
                    }
                }
                for (reason, status) in report_facts(left, right) {
                    fact(budget, findings, reason, status)?;
                }
            }
            (Some(_), None) => fact(budget, findings, Reason::Presence, Status::DeclaredOnly)?,
            (None, Some(_)) => fact(budget, findings, Reason::Presence, Status::ObservedOnly)?,
            _ => return Err(Error::Invalid("named owner kind mismatch")),
        }
    }
    Ok(())
}

/// Diagnostic state, reservation and ownership are deliberately not configuration equality.
fn report_facts(left: &ReportControl, right: &ReportControl) -> [(Reason, Status); 9] {
    let equality = |equal: bool| {
        if equal {
            Status::Agreement
        } else {
            Status::Conflict
        }
    };
    let optional = |equal: bool, known: bool| {
        if !known {
            Status::Unknown
        } else {
            equality(equal)
        }
    };
    let options = if left.options.sequence_number != right.options.sequence_number
        || left.options.report_time_stamp != right.options.report_time_stamp
        || left.options.reason_for_inclusion != right.options.reason_for_inclusion
        || left.options.data_set_name != right.options.data_set_name
        || left.options.data_reference != right.options.data_reference
        || left.options.entry_id != right.options.entry_id
        || left.options.conf_rev != right.options.conf_rev
    {
        Status::Conflict
    } else {
        optional(
            left.options.buffer_overflow == right.options.buffer_overflow,
            left.options.buffer_overflow.is_some() && right.options.buffer_overflow.is_some(),
        )
    };
    let triggers = if left.triggers.data_change != right.triggers.data_change
        || left.triggers.quality_change != right.triggers.quality_change
        || left.triggers.data_update != right.triggers.data_update
        || left.triggers.integrity != right.triggers.integrity
    {
        Status::Conflict
    } else {
        optional(
            left.triggers.general_interrogation == right.triggers.general_interrogation,
            left.triggers.general_interrogation.is_some()
                && right.triggers.general_interrogation.is_some(),
        )
    };
    let data_set = match (&left.data_set, &right.data_set) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.domain == right.domain
                && left.logical_node == right.logical_node
                && left.name == right.name
        }
        _ => false,
    };
    [
        (Reason::ReportKind, equality(left.kind == right.kind)),
        (
            Reason::ReportId,
            optional(left.report_id == right.report_id, left.report_id.is_some()),
        ),
        (Reason::ReportDataSet, equality(data_set)),
        (
            Reason::ConfigurationRevision,
            equality(left.conf_rev == right.conf_rev),
        ),
        (Reason::ReportOptions, options),
        (Reason::ReportTriggers, triggers),
        (
            Reason::BufferTime,
            equality(left.buffer_time_ms == right.buffer_time_ms),
        ),
        (
            Reason::IntegrityPeriod,
            equality(left.integrity_period_ms == right.integrity_period_ms),
        ),
        (Reason::ReportAllocation, Status::Unknown),
    ]
}

#[cfg(test)]
mod tests {
    use super::{enumeration, report_facts, EnumValue, MmsScalar, Reason, Status};
    use crate::scl::{Document, Limits};
    use std::error::Error;

    /// Optional declaration omissions cannot hide known RCB configuration conflicts.
    #[test]
    fn known_report_bits_conflict_even_when_optional_bits_are_unknown() -> Result<(), Box<dyn Error>>
    {
        let source = include_str!("../../tests/fixtures/scl/engineering.scd");
        let mut declared = Document::parse(source.as_bytes(), Limits::default())?.compile()?;
        let mut observed = Document::parse(source.as_bytes(), Limits::default())?.compile()?;
        let left = &mut declared.servers[0].logical_devices[0].logical_nodes[0].reports[0];
        left.options.buffer_overflow = None;
        left.triggers.general_interrogation = None;
        let right = &mut observed.servers[0].logical_devices[0].logical_nodes[0].reports[0];
        right.options.buffer_overflow = Some(false);
        right.triggers.general_interrogation = Some(false);
        let facts = report_facts(left, right);
        assert!(facts.contains(&(Reason::ReportOptions, Status::Unknown)));
        assert!(facts.contains(&(Reason::ReportTriggers, Status::Unknown)));
        right.options.data_reference = !left.options.data_reference;
        right.triggers.data_change = !left.triggers.data_change;
        let facts = report_facts(left, right);
        assert!(facts.contains(&(Reason::ReportOptions, Status::Conflict)));
        assert!(facts.contains(&(Reason::ReportTriggers, Status::Conflict)));
        Ok(())
    }

    /// Enum wire widths establish representability without guessing labels or a fixed width.
    #[test]
    fn enum_integer_width_is_checked_against_all_declared_ordinals() {
        let values = [
            EnumValue {
                ordinal: 1,
                label: "on".into(),
            },
            EnumValue {
                ordinal: 200,
                label: "custom".into(),
            },
        ];
        assert_eq!(enumeration(&values, MmsScalar::Signed(8)), Status::Conflict);
        assert_eq!(
            enumeration(&values, MmsScalar::Signed(16)),
            Status::Agreement
        );
        assert_eq!(enumeration(&values, MmsScalar::Boolean), Status::Conflict);
        assert_eq!(
            enumeration(&values[..1], MmsScalar::Signed(8)),
            Status::Agreement
        );
    }
}
