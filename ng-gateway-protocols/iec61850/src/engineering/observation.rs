//! Bounded MMS evidence compiles into the same immutable graph as SCL.

use super::{
    ArrayDimension, DataNode, DataSet, DataSetMember, FcProjection, FunctionalConstraint,
    LogicalDevice, LogicalNode, MmsScalar, Model, NodeKind, ObservedRead, ObservedReportState,
    ReportControl, ReportDataSet, ReportEvidence, ReportOptions, ReportTriggers, Server, ValueType,
};
use crate::{
    asn1::{BitStringValue, DecodeBudget, Limits as SchemaLimits, ObjectIdentifier},
    error::ProtocolError,
    mms::{
        alternate::{AlternateAccess, Entry, Selection},
        codec::{ObjectName, TypeSpecification, VariableDefinition},
        data::{AccessResult, Data},
        model::{Limits as ValueLimits, Shape},
        named::{Definition as NamedDefinition, Resolver as TypeResolver},
        report::rcb::{Kind, Layout},
    },
};
use std::{borrow::Cow, collections::BTreeSet, mem::size_of};

/// Observation compilation owns no transport, SDK identities or field clock.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_nodes: usize,
    pub max_bytes: usize,
    pub max_depth: usize,
    pub max_array_elements: u32,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_nodes: 65536,
            max_bytes: 8 * 1024 * 1024,
            max_depth: 12,
            max_array_elements: 4096,
        }
    }
}
/// Incomplete or ambiguous type evidence never produces a guessed declaration.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid observed engineering: {0}")]
    Invalid(&'static str),
    #[error("observed engineering resource exhausted: {0}")]
    Limit(&'static str),
    #[error("conflicting observed engineering: {0}")]
    Conflict(&'static str),
    #[error("observed engineering allocation failed")]
    Allocation,
    #[error("unsupported observed engineering: {0}")]
    Unsupported(&'static str),
}

impl From<ProtocolError> for Error {
    fn from(error: ProtocolError) -> Self {
        match error {
            ProtocolError::LimitExceeded { resource, .. } => Self::Limit(resource),
            ProtocolError::AllocationFailed => Self::Allocation,
            ProtocolError::UnsupportedValueModel(reason) => Self::Unsupported(reason),
            _ => Self::Invalid("native observed value schema"),
        }
    }
}
/// One actual FC-specific data-object type from a verified MMS association.
pub struct Fcd<'a, 'wire> {
    pub domain: &'a str,
    pub logical_node: &'a str,
    pub object: &'a str,
    pub functional_constraint: FunctionalConstraint,
    pub specification: &'a TypeSpecification<'wire>,
    /// Actual complete read result; None preserves type-only observation.
    pub read: Option<&'a AccessResult<'wire>>,
}
impl<'a> Fcd<'a, '_> {
    fn identity(&self) -> (&'a str, &'a str, &'a str, u8) {
        (
            self.domain,
            self.logical_node,
            self.object,
            self.functional_constraint as u8,
        )
    }
}
/// All inputs must come from the same captured association; host fences prove that fact.
pub struct Input<'a, 'wire> {
    /// Actual closed variable streams; an empty set preserves unobserved directory authority.
    pub variable_directories: &'a [Variables<'a, 'a>],
    /// Complete scoped definitions actually read on this captured association.
    pub named_types: &'a [NamedDefinition<'a, 'wire>],
    pub domains: &'a [&'a str],
    pub fcds: &'a [Fcd<'a, 'wire>],
    pub data_sets: &'a [ObservedDataSet<'a, 'wire>],
    pub reports: &'a [ObservedReport<'a, 'wire>],
}

/// The caller retains the raw pages while model compilation verifies their exact type coverage.
pub struct Variables<'stream, 'name> {
    /// Exact domain on which the original GetNameList requests succeeded.
    pub domain: &'name str,
    /// Canonical original-page stream, never a serialized completeness boolean.
    pub stream: &'stream super::directory::Stream<'name>,
}

/// Complete raw names are copied only after terminal page and exact FCD coverage validation.
#[derive(Debug)]
pub struct VariableDirectory {
    names: Box<[Box<str>]>,
}

impl VariableDirectory {
    /// Original names, not a synthesized SCL/native layout.
    pub fn names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.names.iter().map(Box::as_ref)
    }
}

/// Complete actual RCB type and value from the captured association.
pub struct ObservedReport<'a, 'wire> {
    pub domain: &'a str,
    pub logical_node: &'a str,
    pub name: &'a str,
    pub kind: Kind,
    pub specification: &'a TypeSpecification<'wire>,
    pub value: &'a Data<'wire>,
}

/// One complete ordered list returned by GetNamedVariableListAttributes.
pub struct ObservedDataSet<'a, 'wire> {
    pub domain: &'a str,
    pub logical_node: &'a str,
    pub name: &'a str,
    pub deletable: bool,
    pub members: &'a [VariableDefinition<'wire>],
}
struct Budget {
    limits: Limits,
    nodes: usize,
    bytes: usize,
}
impl Budget {
    /// Copy immutable borrowed read evidence under the graph's cumulative node/byte quota.
    fn value(&mut self, value: &Data<'_>, depth: usize) -> Result<Data<'static>, Error> {
        if depth > self.limits.max_depth {
            return Err(Error::Limit("observed value depth"));
        }
        self.node::<Data<'_>>()?;
        Ok(match value {
            Data::Array(values) | Data::Structure(values) => {
                let mut owned = Vec::new();
                for value in values {
                    let value = self.value(value, depth + 1)?;
                    self.push(&mut owned, value)?;
                }
                if matches!(value, Data::Array(_)) {
                    Data::Array(owned)
                } else {
                    Data::Structure(owned)
                }
            }
            Data::Boolean(value) => Data::Boolean(*value),
            Data::Integer(value) => Data::Integer(*value),
            Data::Unsigned(value) => Data::Unsigned(*value),
            Data::Float(value) => Data::Float(*value),
            Data::BinaryTime(value) => Data::BinaryTime(*value),
            Data::UtcTime(value) => Data::UtcTime(*value),
            Data::VisibleString(value) => {
                Data::VisibleString(Cow::Owned(self.text(value)?.into_string()))
            }
            Data::MmsString(value) => Data::MmsString(Cow::Owned(self.text(value)?.into_string())),
            Data::OctetString(value) => {
                Data::OctetString(Cow::Owned(self.octets(value)?.into_vec()))
            }
            Data::BitString(bits) | Data::BooleanArray(bits) => {
                let bits = bits
                    .as_bits()
                    .map_err(|_| Error::Invalid("observed bits"))?;
                let owned = BitStringValue::new(
                    Cow::Owned(self.octets(bits.bytes())?.into_vec()),
                    bits.unused_bits(),
                )
                .map_err(|_| Error::Invalid("observed bits"))?;
                if matches!(value, Data::BitString(_)) {
                    Data::BitString(owned)
                } else {
                    Data::BooleanArray(owned)
                }
            }
            Data::ObjectIdentifier(value) => {
                let mut retention =
                    crate::asn1::retention::Budget::new(crate::asn1::retention::Limits {
                        max_depth: self.limits.max_depth,
                        max_nodes: self.limits.max_nodes,
                        max_bytes: self.limits.max_bytes.saturating_sub(self.bytes),
                    })
                    .map_err(|_| Error::Limit("observed OID bytes"))?;
                let owned = ObjectIdentifier::new(value.contents())
                    .and_then(|value| value.retain(&mut retention))
                    .map_err(Error::from)?;
                self.charge(retention.used_bytes())?;
                Data::ObjectIdentifier(owned)
            }
        })
    }

    fn octets(&mut self, value: &[u8]) -> Result<Box<[u8]>, Error> {
        self.charge(value.len())?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(value.len())
            .map_err(|_| Error::Allocation)?;
        bytes.extend_from_slice(value);
        Ok(bytes.into_boxed_slice())
    }

    fn variable(
        &mut self,
        value: &VariableDefinition<'_>,
    ) -> Result<VariableDefinition<'static>, Error> {
        self.node::<VariableDefinition<'_>>()?;
        let copy = |budget: &mut Self, value: &str| -> Result<Cow<'static, str>, Error> {
            if value.is_empty()
                || value.len() > 255
                || !value.is_ascii()
                || value.bytes().any(|byte| byte.is_ascii_control())
            {
                return Err(Error::Invalid("native member identifier"));
            }
            Ok(Cow::Owned(budget.text(value)?.into_string()))
        };
        let name = match &value.name {
            ObjectName::Domain { domain, item } => ObjectName::Domain {
                domain: copy(self, domain)?,
                item: copy(self, item)?,
            },
            ObjectName::Vmd(item) => ObjectName::Vmd(copy(self, item)?),
            ObjectName::Association(item) => ObjectName::Association(copy(self, item)?),
        };
        let alternate_access = value
            .alternate_access
            .as_ref()
            .map(|access| self.access(access, 1))
            .transpose()?;
        Ok(VariableDefinition {
            name,
            alternate_access,
        })
    }

    fn access(
        &mut self,
        value: &AlternateAccess<'_>,
        depth: usize,
    ) -> Result<AlternateAccess<'static>, Error> {
        if depth > self.limits.max_depth
            || value.entries.is_empty()
            || value.entries.len() > self.limits.max_nodes
        {
            return Err(Error::Limit("native member access depth or cardinality"));
        }
        self.node::<AlternateAccess<'_>>()?;
        let mut entries = Vec::new();
        for entry in &value.entries {
            self.node::<Entry<'_>>()?;
            let selection = match &entry.selection {
                Selection::Component(name) => {
                    identifier(name)?;
                    Selection::Component(Cow::Owned(self.text(name)?.into_string()))
                }
                Selection::Index(index) => Selection::Index(*index),
                Selection::IndexRange { low_index, count } => {
                    if *count == 0 || low_index.checked_add(count - 1).is_none() {
                        return Err(Error::Invalid("native member index range"));
                    }
                    Selection::IndexRange {
                        low_index: *low_index,
                        count: *count,
                    }
                }
                Selection::AllElements => Selection::AllElements,
            };
            let component_name = entry
                .component_name
                .as_deref()
                .map(|name| {
                    identifier(name)?;
                    self.text(name).map(|name| Cow::Owned(name.into_string()))
                })
                .transpose()?;
            let nested = entry
                .nested
                .as_ref()
                .map(|access| self.access(access, depth + 1))
                .transpose()?;
            self.push(
                &mut entries,
                Entry {
                    component_name,
                    selection,
                    nested,
                },
            )?;
        }
        Ok(AlternateAccess { entries })
    }

    fn charge(&mut self, bytes: usize) -> Result<(), Error> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .filter(|bytes| *bytes <= self.limits.max_bytes)
            .ok_or(Error::Limit("model bytes"))?;
        Ok(())
    }
    fn node<T>(&mut self) -> Result<(), Error> {
        self.nodes = self
            .nodes
            .checked_add(1)
            .filter(|nodes| *nodes <= self.limits.max_nodes)
            .ok_or(Error::Limit("model nodes"))?;
        self.charge(size_of::<T>() * 2)
    }
    /// Admit each geometric capacity increase before allocating its backing storage.
    fn push<T>(&mut self, values: &mut Vec<T>, value: T) -> Result<(), Error> {
        if values.len() == values.capacity() {
            let capacity = if values.capacity() == 0 {
                4
            } else {
                values
                    .capacity()
                    .checked_mul(2)
                    .ok_or(Error::Limit("vector capacity"))?
            };
            self.charge(
                capacity
                    .checked_sub(values.capacity())
                    .and_then(|count| count.checked_mul(size_of::<T>()))
                    .ok_or(Error::Limit("vector bytes"))?,
            )?;
            values
                .try_reserve_exact(capacity - values.len())
                .map_err(|_| Error::Allocation)?;
        }
        values.push(value);
        Ok(())
    }
    fn text(&mut self, value: &str) -> Result<Box<str>, Error> {
        self.charge(value.len())?;
        let mut copy = String::new();
        copy.try_reserve_exact(value.len())
            .map_err(|_| Error::Allocation)?;
        copy.push_str(value);
        Ok(copy.into_boxed_str())
    }
    fn index<T>(&mut self, values: &[T], name: impl Fn(&T) -> &str) -> Result<Box<[usize]>, Error> {
        self.charge(
            values
                .len()
                .checked_mul(size_of::<usize>())
                .ok_or(Error::Limit("indices"))?,
        )?;
        let mut indices = Vec::new();
        indices
            .try_reserve_exact(values.len())
            .map_err(|_| Error::Allocation)?;
        indices.extend(0..values.len());
        indices.sort_unstable_by(|left, right| name(&values[*left]).cmp(name(&values[*right])));
        Ok(indices.into_boxed_slice())
    }
}
fn identifier(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name.len() > 255
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(Error::Invalid("identifier"));
    }
    Ok(())
}

impl Model {
    /// Compile actual FCD types while leaving declaration-only metadata absent.
    pub fn from_observations(input: Input<'_, '_>, limits: Limits) -> Result<Self, Error> {
        if limits.max_nodes == 0
            || limits.max_bytes == 0
            || !(1..=64).contains(&limits.max_depth)
            || limits.max_array_elements == 0
        {
            return Err(Error::Invalid("limits"));
        }
        if input.fcds.len() > limits.max_nodes || input.domains.len() > limits.max_nodes {
            return Err(Error::Limit("model nodes"));
        }
        let mut budget = Budget {
            limits,
            nodes: 0,
            bytes: 0,
        };
        let mut type_budget = DecodeBudget::new(SchemaLimits {
            max_items: limits.max_nodes,
            max_allocation_bytes: limits.max_bytes,
            max_work: limits
                .max_bytes
                .checked_mul(4)
                .ok_or(Error::Limit("type resolution work"))?,
            ..SchemaLimits::default()
        })
        .map_err(Error::from)?;
        let types = TypeResolver::new(input.named_types, &mut type_budget).map_err(Error::from)?;
        budget.charge(type_budget.usage().allocation_bytes)?;
        budget.node::<Server>()?;
        let mut server = Server {
            ied_name: None,
            access_points: Vec::new(),
            logical_devices: Vec::new(),
            device_indices: Box::default(),
        };
        for domain in input.domains {
            identifier(domain)?;
            budget.node::<LogicalDevice>()?;
            let domain = budget.text(domain)?;
            budget.push(
                &mut server.logical_devices,
                LogicalDevice {
                    declared_instance: None,
                    domain,
                    logical_nodes: Vec::new(),
                    node_indices: Box::default(),
                    observed_directory: None,
                },
            )?;
        }
        server.device_indices = budget.index(&server.logical_devices, |device| &device.domain)?;
        if server.device_indices.windows(2).any(|indices| {
            server.logical_devices[indices[0]].domain == server.logical_devices[indices[1]].domain
        }) {
            return Err(Error::Invalid("duplicate domain"));
        }
        // One bounded sorted scratch index groups FCDs without quadratic LN/DO searches.
        budget.charge(
            input
                .fcds
                .len()
                .checked_mul(size_of::<usize>())
                .ok_or(Error::Limit("FCD index"))?,
        )?;
        let mut order = Vec::new();
        order
            .try_reserve_exact(input.fcds.len())
            .map_err(|_| Error::Allocation)?;
        order.extend(0..input.fcds.len());
        order.sort_unstable_by(|left, right| {
            input.fcds[*left]
                .identity()
                .cmp(&input.fcds[*right].identity())
        });
        if order
            .windows(2)
            .any(|indices| input.fcds[indices[0]].identity() == input.fcds[indices[1]].identity())
        {
            return Err(Error::Invalid("duplicate FCD type"));
        }
        let owner_count = input
            .fcds
            .len()
            .checked_add(input.data_sets.len())
            .and_then(|count| count.checked_add(input.reports.len()))
            .ok_or(Error::Limit("owner index"))?;
        if input.data_sets.len() > limits.max_nodes {
            return Err(Error::Limit("data set count"));
        }
        budget.charge(
            owner_count
                .checked_mul(size_of::<(&str, &str)>())
                .ok_or(Error::Limit("owner index bytes"))?,
        )?;
        let mut owners = Vec::new();
        owners
            .try_reserve_exact(owner_count)
            .map_err(|_| Error::Allocation)?;
        owners.extend(input.fcds.iter().map(|fcd| (fcd.domain, fcd.logical_node)));
        owners.extend(
            input
                .data_sets
                .iter()
                .map(|set| (set.domain, set.logical_node)),
        );
        if input.reports.len() > limits.max_nodes {
            return Err(Error::Limit("report count"));
        }
        owners.extend(
            input
                .reports
                .iter()
                .map(|report| (report.domain, report.logical_node)),
        );
        owners.sort_unstable();
        owners.dedup();
        for (domain, name) in owners {
            identifier(name)?;
            let position = server
                .device_indices
                .binary_search_by(|index| {
                    server.logical_devices[*index].domain.as_ref().cmp(domain)
                })
                .map_err(|_| Error::Invalid("observed owner domain not enumerated"))?;
            let device = &mut server.logical_devices[server.device_indices[position]];
            budget.node::<LogicalNode>()?;
            let name = budget.text(name)?;
            budget.push(
                &mut device.logical_nodes,
                LogicalNode {
                    name,
                    declared_class: None,
                    objects: Vec::new(),
                    object_indices: Box::default(),
                    instance_values: Vec::new(),
                    instance_value_indices: Box::default(),
                    data_sets: Vec::new(),
                    reports: Vec::new(),
                    goose: Vec::new(),
                },
            )?;
        }
        for device in &mut server.logical_devices {
            device.node_indices = budget.index(&device.logical_nodes, |node| &node.name)?;
        }
        let mut previous: Option<usize> = None;
        for index in order {
            let fcd = &input.fcds[index];
            identifier(fcd.logical_node)?;
            identifier(fcd.object)?;
            let position = server
                .device_indices
                .binary_search_by(|index| {
                    server.logical_devices[*index]
                        .domain
                        .as_ref()
                        .cmp(fcd.domain)
                })
                .map_err(|_| Error::Invalid("FCD domain not enumerated"))?;
            let device = &mut server.logical_devices[server.device_indices[position]];
            let previous_fcd = previous.map(|index| &input.fcds[index]);
            let same_node = previous_fcd.is_some_and(|prior| {
                prior.domain == fcd.domain && prior.logical_node == fcd.logical_node
            });
            let before = type_budget.usage().allocation_bytes;
            let resolved;
            let specification = if fcd
                .specification
                .named_references(limits.max_depth, &mut type_budget)
                .map_err(Error::from)?
                .is_empty()
            {
                fcd.specification
            } else {
                resolved = types
                    .resolve(fcd.specification, limits.max_depth, &mut type_budget)
                    .map_err(Error::from)?;
                &resolved
            };
            budget.charge(type_budget.usage().allocation_bytes - before)?;
            let mut candidate = data(
                fcd.object,
                specification,
                fcd.functional_constraint,
                true,
                1,
                &mut budget,
            )?;
            if let Some(result) = fcd.read {
                if let AccessResult::Success(value) = result {
                    let mut charge = 0;
                    let shape = Shape::compile(
                        specification,
                        ValueLimits {
                            max_depth: limits.max_depth,
                            max_array_elements: limits.max_array_elements,
                            max_bytes: limits.max_bytes.saturating_sub(budget.bytes),
                        },
                        &mut charge,
                    )
                    .map_err(Error::from)?;
                    budget.charge(charge)?;
                    shape.validate(value).map_err(|error| match error {
                        ProtocolError::LimitExceeded { .. } | ProtocolError::AllocationFailed => {
                            Error::from(error)
                        }
                        _ => Error::Conflict("observed read value differs from captured type"),
                    })?;
                }
                budget.node::<ObservedRead>()?;
                let result = match result {
                    AccessResult::Failure(error) => AccessResult::Failure(*error),
                    AccessResult::Success(value) => AccessResult::Success(budget.value(value, 0)?),
                };
                budget.push(
                    &mut candidate.observed_reads,
                    ObservedRead {
                        functional_constraint: fcd.functional_constraint,
                        result,
                    },
                )?;
            }
            let position = device
                .node_indices
                .binary_search_by(|index| {
                    device.logical_nodes[*index]
                        .name
                        .as_ref()
                        .cmp(fcd.logical_node)
                })
                .map_err(|_| Error::Invalid("FCD owner missing"))?;
            let node = &mut device.logical_nodes[device.node_indices[position]];
            if same_node && previous_fcd.is_some_and(|prior| prior.object == fcd.object) {
                merge(
                    node.objects
                        .last_mut()
                        .ok_or(Error::Invalid("FCD object missing"))?,
                    candidate,
                    &mut budget,
                )?;
            } else {
                budget.push(&mut node.objects, candidate)?;
            }
            previous = Some(index);
        }
        for device in &mut server.logical_devices {
            for node in &mut device.logical_nodes {
                node.object_indices = budget.index(&node.objects, |object| &object.name)?;
            }
        }
        budget.charge(
            input
                .data_sets
                .len()
                .checked_mul(size_of::<usize>())
                .ok_or(Error::Limit("data set index"))?,
        )?;
        let mut sets = Vec::new();
        sets.try_reserve_exact(input.data_sets.len())
            .map_err(|_| Error::Allocation)?;
        sets.extend(0..input.data_sets.len());
        sets.sort_unstable_by_key(|index| {
            let set = &input.data_sets[*index];
            (set.domain, set.logical_node, set.name)
        });
        if sets.windows(2).any(|indices| {
            let left = &input.data_sets[indices[0]];
            let right = &input.data_sets[indices[1]];
            (left.domain, left.logical_node, left.name)
                == (right.domain, right.logical_node, right.name)
        }) {
            return Err(Error::Invalid("duplicate observed data set"));
        }
        for index in sets {
            let input = &input.data_sets[index];
            identifier(input.name)?;
            if input.members.len() > limits.max_nodes {
                return Err(Error::Limit("data set members"));
            }
            let position = server
                .device_indices
                .binary_search_by(|index| {
                    server.logical_devices[*index]
                        .domain
                        .as_ref()
                        .cmp(input.domain)
                })
                .map_err(|_| Error::Invalid("data set domain missing"))?;
            let device = &mut server.logical_devices[server.device_indices[position]];
            let position = device
                .node_indices
                .binary_search_by(|index| {
                    device.logical_nodes[*index]
                        .name
                        .as_ref()
                        .cmp(input.logical_node)
                })
                .map_err(|_| Error::Invalid("data set node missing"))?;
            let node = &mut device.logical_nodes[device.node_indices[position]];
            budget.node::<DataSet>()?;
            let mut set = DataSet {
                name: budget.text(input.name)?,
                members: Vec::new(),
                observed_deletable: Some(input.deletable),
            };
            for member in input.members {
                budget.node::<DataSetMember>()?;
                let variable = budget.variable(member)?;
                budget.push(&mut set.members, DataSetMember { variable })?;
            }
            budget.push(&mut node.data_sets, set)?;
        }
        budget.charge(
            input
                .reports
                .len()
                .checked_mul(size_of::<usize>())
                .ok_or(Error::Limit("report index"))?,
        )?;
        let mut reports = Vec::new();
        reports
            .try_reserve_exact(input.reports.len())
            .map_err(|_| Error::Allocation)?;
        reports.extend(0..input.reports.len());
        reports.sort_unstable_by_key(|index| {
            let report = &input.reports[*index];
            (report.domain, report.logical_node, report.name)
        });
        if reports.windows(2).any(|indices| {
            let left = &input.reports[indices[0]];
            let right = &input.reports[indices[1]];
            (left.domain, left.logical_node, left.name)
                == (right.domain, right.logical_node, right.name)
        }) {
            return Err(Error::Invalid("duplicate observed RCB"));
        }
        for index in reports {
            let input = &input.reports[index];
            identifier(input.name)?;
            let before = type_budget.usage().allocation_bytes;
            let resolved;
            let specification = if input
                .specification
                .named_references(limits.max_depth, &mut type_budget)
                .map_err(Error::from)?
                .is_empty()
            {
                input.specification
            } else {
                resolved = types
                    .resolve(input.specification, limits.max_depth, &mut type_budget)
                    .map_err(Error::from)?;
                &resolved
            };
            budget.charge(type_budget.usage().allocation_bytes - before)?;
            let layout = Layout::from_type(input.kind, specification).map_err(Error::from)?;
            let state = layout.read(input.value).map_err(Error::from)?;
            let data_set = if state.data_set.is_empty() {
                None
            } else {
                let (domain, item) = state
                    .data_set
                    .split_once('/')
                    .ok_or(Error::Invalid("observed RCB data-set scope"))?;
                let (node, name) = item
                    .split_once('$')
                    .ok_or(Error::Invalid("observed RCB data-set name"))?;
                identifier(domain)?;
                identifier(node)?;
                identifier(name)?;
                server
                    .device(domain)
                    .and_then(|device| device.node(node))
                    .and_then(|node| node.data_sets.iter().find(|set| set.name.as_ref() == name))
                    .ok_or(Error::Invalid("observed RCB data set absent from capture"))?;
                budget.node::<ReportDataSet>()?;
                Some(ReportDataSet {
                    domain: budget.text(domain)?,
                    logical_node: budget.text(node)?,
                    name: budget.text(name)?,
                })
            };
            budget.node::<ReportControl>()?;
            let observed = ObservedReportState {
                reported_options: state.options,
                reported_triggers: state.triggers,
                enabled: state.enabled,
                reservation: state.reservation,
                sequence_number: state.sequence_number,
                general_interrogation: state.general_interrogation,
                purge_buffer: state.purge_buffer,
                entry_id: state
                    .entry_id
                    .map(|value| budget.octets(value))
                    .transpose()?,
                time_of_entry: state.time_of_entry,
                reservation_time_seconds: state.reservation_time_seconds,
                owner: state.owner.map(|value| budget.octets(value)).transpose()?,
            };
            let report = ReportControl {
                name: budget.text(input.name)?,
                kind: input.kind,
                data_set,
                report_id: Some(budget.text(state.report_id)?),
                evidence: ReportEvidence::Observed(observed),
                conf_rev: state.conf_rev,
                buffer_time_ms: state.buffer_time_ms,
                integrity_period_ms: state.integrity_period_ms,
                triggers: ReportTriggers {
                    data_change: state.triggers.data_change,
                    quality_change: state.triggers.quality_change,
                    data_update: state.triggers.data_update,
                    integrity: state.triggers.integrity,
                    general_interrogation: Some(state.triggers.general_interrogation),
                },
                options: ReportOptions {
                    sequence_number: state.options.sequence_number,
                    report_time_stamp: state.options.report_time_stamp,
                    reason_for_inclusion: state.options.reason_for_inclusion,
                    data_set_name: state.options.data_set_name,
                    data_reference: state.options.data_reference,
                    entry_id: state.options.entry_id,
                    conf_rev: state.options.conf_rev,
                    buffer_overflow: Some(state.options.buffer_overflow),
                },
            };
            let position = server
                .device_indices
                .binary_search_by(|index| {
                    server.logical_devices[*index]
                        .domain
                        .as_ref()
                        .cmp(input.domain)
                })
                .map_err(|_| Error::Invalid("observed RCB domain missing"))?;
            let device = &mut server.logical_devices[server.device_indices[position]];
            let position = device
                .node_indices
                .binary_search_by(|index| {
                    device.logical_nodes[*index]
                        .name
                        .as_ref()
                        .cmp(input.logical_node)
                })
                .map_err(|_| Error::Invalid("observed RCB LN missing"))?;
            budget.push(
                &mut device.logical_nodes[device.node_indices[position]].reports,
                report,
            )?;
        }
        let mut directory_checkpoint = || Ok(());
        let mut directory_work = super::work::Work::new(
            limits.max_bytes.saturating_mul(4),
            &mut directory_checkpoint,
        )
        .map_err(Error::from)?;
        for directory in input.variable_directories {
            directory_work
                .named_index(server.logical_devices.len(), directory.domain)
                .map_err(Error::from)?;
            identifier(directory.domain)?;
            let position = server
                .device_indices
                .binary_search_by(|index| {
                    server.logical_devices[*index]
                        .domain
                        .as_ref()
                        .cmp(directory.domain)
                })
                .map_err(|_| Error::Invalid("variable directory domain not enumerated"))?;
            let device = &mut server.logical_devices[server.device_indices[position]];
            if device.observed_directory.is_some() {
                return Err(Error::Invalid("duplicate complete variable directory"));
            }
            let work = &mut directory_work;
            directory.stream.finish(work).map_err(Error::from)?;
            let mut expected = BTreeSet::new();
            let mut actual = BTreeSet::new();
            let mut names = Vec::new();
            budget.charge(
                directory
                    .stream
                    .len()
                    .checked_mul(size_of::<Box<str>>())
                    .ok_or(Error::Limit("complete directory names"))?,
            )?;
            names
                .try_reserve_exact(directory.stream.len())
                .map_err(|_| Error::Allocation)?;
            for name in directory.stream.names() {
                work.visit(
                    name.len().saturating_mul(
                        (usize::BITS - expected.len().leading_zeros()) as usize + 2,
                    ),
                )
                .map_err(Error::from)?;
                if let super::directory::Name::Fcd(root) =
                    super::directory::Name::try_from(name).map_err(Error::from)?
                {
                    let key = (
                        root.logical_node,
                        root.object,
                        root.functional_constraint as u8,
                    );
                    if !expected.contains(&key) {
                        budget.charge(size_of::<(&str, &str, u8)>() + 64)?;
                        expected.insert(key);
                    }
                }
                names.push(budget.text(name)?);
            }
            for node in &device.logical_nodes {
                for object in &node.objects {
                    for fc in object.constraints() {
                        work.visit((node.name.len() + object.name.len() + 1).saturating_mul(
                            (usize::BITS - actual.len().leading_zeros()) as usize + 2,
                        ))
                        .map_err(Error::from)?;
                        budget.charge(size_of::<(&str, &str, u8)>() + 64)?;
                        actual.insert((node.name.as_ref(), object.name.as_ref(), fc as u8));
                    }
                }
            }
            work.visit(
                expected
                    .len()
                    .saturating_add(actual.len())
                    .saturating_mul(511),
            )
            .map_err(Error::from)?;
            if expected != actual {
                return Err(Error::Conflict(
                    "complete variable directory and actual FCD types differ",
                ));
            }
            work.finish().map_err(Error::from)?;
            device.observed_directory = Some(VariableDirectory {
                names: names.into_boxed_slice(),
            });
        }
        let mut servers = Vec::new();
        budget.push(&mut servers, server)?;
        Ok(Self { servers })
    }
}
fn data(
    name: &str,
    specification: &TypeSpecification<'_>,
    fc: FunctionalConstraint,
    root: bool,
    depth: usize,
    budget: &mut Budget,
) -> Result<DataNode, Error> {
    if depth > budget.limits.max_depth {
        return Err(Error::Limit("type depth"));
    }
    budget.node::<DataNode>()?;
    let mut array_dimensions = Vec::new();
    let mut specification = specification;
    let mut element_depth = depth;
    while let TypeSpecification::Array {
        packed,
        elements,
        element,
    } = specification
    {
        if *elements == 0 || *elements > budget.limits.max_array_elements {
            return Err(Error::Limit("array cardinality"));
        }
        element_depth += 1;
        if element_depth > budget.limits.max_depth {
            return Err(Error::Limit("type depth"));
        }
        budget.node::<ArrayDimension>()?;
        budget.push(
            &mut array_dimensions,
            ArrayDimension {
                count: Some(*elements),
                packed: Some(*packed),
                count_reference: None,
            },
        )?;
        specification = element;
    }
    let mut node = DataNode {
        name: budget.text(name)?,
        kind: NodeKind::Structure,
        array_dimensions: array_dimensions.into_boxed_slice(),
        structure_packed: None,
        projections: Vec::new(),
        observed_reads: Vec::new(),
        functional_constraint: (!root).then_some(fc),
        value_kind: None,
        change_triggers: None,
        default_values: Vec::new(),
        children: Vec::new(),
        child_indices: Box::default(),
        constraint_mask: fc.mask(),
    };
    if let TypeSpecification::Structure { packed, components } = specification {
        node.structure_packed = Some(*packed);
        if root {
            node.kind = NodeKind::DataObject {
                cdc: None,
                transient: None,
            };
        }
        for component in components {
            let name = component
                .name
                .as_deref()
                .ok_or(Error::Unsupported("unnamed structure component"))?;
            identifier(name)?;
            let child = data(
                name,
                &component.specification,
                fc,
                false,
                element_depth + 1,
                budget,
            )?;
            budget.push(&mut node.children, child)?;
        }
        node.child_indices = budget.index(&node.children, |child| &child.name)?;
        if node
            .child_indices
            .windows(2)
            .any(|indices| node.children[indices[0]].name == node.children[indices[1]].name)
        {
            return Err(Error::Invalid("duplicate structure component"));
        }
    } else {
        if root {
            return Err(Error::Invalid("FCD is not a structured data object"));
        }
        node.kind = NodeKind::Value(ValueType::Observed(MmsScalar::try_from(specification)?));
    }
    budget.charge(size_of::<FcProjection>() * 2)?;
    budget.charge(
        node.children
            .len()
            .checked_mul(size_of::<usize>())
            .ok_or(Error::Limit("projection order"))?,
    )?;
    let mut child_order = Vec::new();
    child_order
        .try_reserve_exact(node.children.len())
        .map_err(|_| Error::Allocation)?;
    child_order.extend(0..node.children.len());
    budget.charge(
        node.array_dimensions
            .len()
            .checked_mul(size_of::<ArrayDimension>())
            .ok_or(Error::Limit("projection dimensions"))?,
    )?;
    let mut dimensions = Vec::new();
    dimensions
        .try_reserve_exact(node.array_dimensions.len())
        .map_err(|_| Error::Allocation)?;
    dimensions.extend_from_slice(&node.array_dimensions);
    budget.push(
        &mut node.projections,
        FcProjection {
            functional_constraint: fc,
            array_dimensions: dimensions.into_boxed_slice(),
            structure_packed: node.structure_packed,
            child_order: child_order.into_boxed_slice(),
        },
    )?;
    Ok(node)
}

/// Union semantic names while retaining every FC's independent wire ordering.
fn merge(target: &mut DataNode, mut source: DataNode, budget: &mut Budget) -> Result<(), Error> {
    if !target
        .array_dimensions
        .iter()
        .map(|axis| axis.count)
        .eq(source.array_dimensions.iter().map(|axis| axis.count))
    {
        return Err(Error::Conflict(
            "array cardinality differs across FC projections",
        ));
    }
    match (&target.kind, &source.kind) {
        (NodeKind::DataObject { .. }, NodeKind::DataObject { .. })
        | (NodeKind::Structure, NodeKind::Structure) => {}
        (NodeKind::Value(left), NodeKind::Value(right)) if left == right => {}
        _ => return Err(Error::Conflict("node type differs across FC projections")),
    }
    budget.charge(
        source
            .children
            .len()
            .checked_mul(size_of::<usize>())
            .ok_or(Error::Limit("merge index"))?,
    )?;
    let mut remap = Vec::new();
    remap
        .try_reserve_exact(source.children.len())
        .map_err(|_| Error::Allocation)?;
    for child in source.children {
        let index = match target
            .child_indices
            .binary_search_by(|index| target.children[*index].name.cmp(&child.name))
        {
            Ok(position) => {
                let index = target.child_indices[position];
                merge(&mut target.children[index], child, budget)?;
                index
            }
            Err(_) => {
                let index = target.children.len();
                budget.push(&mut target.children, child)?;
                index
            }
        };
        remap.push(index);
    }
    for projection in &mut source.projections {
        for index in &mut projection.child_order {
            *index = *remap
                .get(*index)
                .ok_or(Error::Invalid("projection child index"))?;
        }
    }
    for projection in source.projections {
        budget.push(&mut target.projections, projection)?;
    }
    for read in source.observed_reads {
        budget.push(&mut target.observed_reads, read)?;
    }
    target.constraint_mask |= source.constraint_mask;
    if target.functional_constraint != source.functional_constraint {
        target.functional_constraint = None;
    }
    for (left, right) in target
        .array_dimensions
        .iter_mut()
        .zip(source.array_dimensions.iter())
    {
        if left.packed != right.packed {
            left.packed = None;
        }
    }
    if target.structure_packed != source.structure_packed {
        target.structure_packed = None;
    }
    target.child_indices = budget.index(&target.children, |child| &child.name)?;
    Ok(())
}
impl From<MmsScalar> for TypeSpecification<'_> {
    /// Restore an actual primitive description without assigning declaration semantics.
    fn from(value: MmsScalar) -> Self {
        match value {
            MmsScalar::Boolean => Self::Boolean,
            MmsScalar::Signed(bits) => Self::Integer(bits),
            MmsScalar::Unsigned(bits) => Self::Unsigned(bits),
            MmsScalar::FloatingPoint {
                format_width,
                exponent_width,
            } => Self::FloatingPoint {
                format_width,
                exponent_width,
            },
            MmsScalar::BitString(size) => Self::BitString(size),
            MmsScalar::OctetString(size) => Self::OctetString(size),
            MmsScalar::VisibleString(size) => Self::VisibleString(size),
            MmsScalar::MmsString(size) => Self::MmsString(size),
            MmsScalar::UtcTime => Self::UtcTime,
            MmsScalar::BinaryTime { date } => Self::BinaryTime(date),
            MmsScalar::GeneralizedTime => Self::GeneralizedTime,
            MmsScalar::Bcd(bits) => Self::Bcd(bits),
            MmsScalar::ObjectIdentifier => Self::ObjectIdentifier,
        }
    }
}

impl TryFrom<&TypeSpecification<'_>> for MmsScalar {
    type Error = Error;
    fn try_from(value: &TypeSpecification<'_>) -> Result<Self, Self::Error> {
        Ok(match value {
            TypeSpecification::Boolean => Self::Boolean,
            TypeSpecification::Integer(bits) => Self::Signed(*bits),
            TypeSpecification::Unsigned(bits) => Self::Unsigned(*bits),
            TypeSpecification::FloatingPoint {
                format_width,
                exponent_width,
            } => Self::FloatingPoint {
                format_width: *format_width,
                exponent_width: *exponent_width,
            },
            TypeSpecification::BitString(length) => Self::BitString(*length),
            TypeSpecification::OctetString(length) => Self::OctetString(*length),
            TypeSpecification::VisibleString(length) => Self::VisibleString(*length),
            TypeSpecification::MmsString(length) => Self::MmsString(*length),
            TypeSpecification::UtcTime => Self::UtcTime,
            TypeSpecification::BinaryTime(date) => Self::BinaryTime { date: *date },
            TypeSpecification::GeneralizedTime => Self::GeneralizedTime,
            TypeSpecification::Bcd(bits) => Self::Bcd(*bits),
            TypeSpecification::ObjectIdentifier => Self::ObjectIdentifier,
            _ => {
                return Err(Error::Unsupported(
                    "container or named primitive specification",
                ))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Budget, Error, Limits};
    use std::mem::size_of;

    #[test]
    fn geometric_backing_capacity_is_admitted_before_allocation() -> Result<(), Error> {
        let mut budget = Budget {
            limits: Limits {
                max_bytes: 4 * size_of::<usize>(),
                ..Limits::default()
            },
            nodes: 0,
            bytes: 0,
        };
        let mut values = Vec::new();
        for value in 0usize..4 {
            budget.push(&mut values, value)?;
        }
        assert_eq!(values.capacity(), 4);
        assert!(matches!(
            budget.push(&mut values, 4),
            Err(Error::Limit("model bytes"))
        ));
        assert_eq!(values, [0, 1, 2, 3]);
        assert_eq!(values.capacity(), 4);
        let mut budget = Budget {
            limits: Limits {
                max_bytes: 3 * size_of::<usize>(),
                ..Limits::default()
            },
            nodes: 0,
            bytes: 0,
        };
        let mut values = Vec::new();
        assert!(matches!(
            budget.push(&mut values, 0usize),
            Err(Error::Limit("model bytes"))
        ));
        assert_eq!(values.capacity(), 0);
        Ok(())
    }
}
