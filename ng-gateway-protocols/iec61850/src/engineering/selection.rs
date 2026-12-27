//! Borrowed selection and field relationships shared by offline and observed model adapters.

use super::{
    BasicType, DataNode, DataSetMember, FunctionalConstraint, LogicalDevice, LogicalNode,
    MmsScalar, NodeKind, PathComponent, Server, ValueType,
};
use crate::mms::{alternate::Selection, codec::ObjectName};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    iter, ptr,
};

/// Invalid selection never yields a partial runtime binding or a synthetic value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Input paths exceed fixed traversal/name bounds.
    #[error("engineering selection exceeds its path or name limit")]
    Limit,
    /// Exact domain/LN/object/child is absent from this server evidence.
    #[error("engineering selection does not identify a model node")]
    Missing,
    /// An array was descended into without an explicit element index.
    #[error("engineering selection requires a concrete array element")]
    WholeArray,
    /// An index selects a scalar or exceeds declared cardinality.
    #[error("engineering selection index is invalid for its declaration")]
    Index,
    /// Engineering evidence has not established this array's element bounds.
    #[error("engineering array cardinality is unresolved")]
    UnresolvedArray,
    /// A field is a container or a CO service rather than a passive FCDA.
    #[error("engineering selection is not a passive value attribute")]
    Value,
    /// Value, quality and time must share the same FCD and concrete common array ancestors.
    #[error("engineering fields do not belong to the same concrete FCD")]
    FieldRelationship,
    /// Quality or source-time evidence has the wrong native representation.
    #[error("engineering quality or source-time field has an invalid native type")]
    FieldType,
    /// A multi-FC leaf requires an explicit caller selection.
    #[error("engineering selection requires an explicit Functional Constraint")]
    AmbiguousConstraint,
    /// Native MMS name/count constraints must be checked before serialization.
    #[error("engineering MMS member exceeds its reference or selection limit")]
    ReferenceLimit,
    /// A report profile cannot treat an aggregate, named output or range as a scalar path.
    #[error("engineering member uses unsupported aggregate or range access")]
    MemberAccess,
}

/// Exact caller path; names and element indices are independent components.
#[derive(Clone, Copy)]
pub struct FieldPath<'a> {
    /// Exact effective MMS domain; declared ldInst is separate metadata.
    pub domain: &'a str,
    /// Exact LN name, including its declared prefix and instance.
    pub logical_node: &'a str,
    /// Explicit FC resolves attributes that exist in more than one observed projection.
    pub functional_constraint: Option<FunctionalConstraint>,
    /// Complete native component path; observed MMS does not prove SDO/DA boundaries.
    pub path: &'a [PathComponent],
}

/// A field borrows one immutable graph; no SDK value or live timestamp is created.
pub struct ResolvedField<'model, 'input> {
    /// Resolved domain owner with independently optional declaration metadata.
    pub device: &'model LogicalDevice,
    /// Exact LN owner.
    pub logical_node: &'model LogicalNode,
    /// Top-level data-object root for the FC-specific MMS projection.
    pub root: &'model DataNode,
    /// Exact selected evidence node, with its FC and native representation.
    pub node: &'model DataNode,
    /// Caller-selected FC, validated against every traversed node.
    pub functional_constraint: Option<FunctionalConstraint>,
    /// Concrete caller path already verified against every array declaration.
    pub path: &'input [PathComponent],
}

/// Native structure traversal; zero remains a concrete element index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step<'a> {
    /// Exact immediate component name.
    Component(&'a str),
    /// Array element position within the actual parent array.
    Index(u32),
}

impl Server {
    /// Resolve a complete evidence path without graph cloning or IO.
    pub fn resolve<'model, 'input>(
        &'model self,
        path: FieldPath<'input>,
    ) -> Result<ResolvedField<'model, 'input>, Error> {
        if path.path.is_empty()
            || path
                .path
                .iter()
                .try_fold(0usize, |size, part| {
                    size.checked_add(1 + part.indices.len())
                })
                .is_none_or(|size| size > 64)
            || [path.domain, path.logical_node]
                .into_iter()
                .chain(path.path.iter().map(|component| component.name.as_ref()))
                .any(|name| {
                    name.is_empty()
                        || name.len() > 255
                        || !name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                })
        {
            return Err(Error::Limit);
        }
        let device = self.device(path.domain).ok_or(Error::Missing)?;
        let logical_node = device.node(path.logical_node).ok_or(Error::Missing)?;
        let root = logical_node
            .object(&path.path[0].name)
            .ok_or(Error::Missing)?;
        let mut node = root;
        for (position, component) in path.path.iter().enumerate() {
            if position > 0 {
                if node.array_dimensions.len() != path.path[position - 1].indices.len() {
                    return Err(Error::WholeArray);
                }
                node = node.child(&component.name).ok_or(Error::Missing)?;
            }
            if path
                .functional_constraint
                .is_some_and(|fc| !node.has_constraint(fc))
            {
                return Err(Error::Missing);
            }
            if node
                .array_dimensions
                .iter()
                .any(|axis| axis.count.is_none())
            {
                return Err(Error::UnresolvedArray);
            }
            if component.indices.len() > node.array_dimensions.len()
                || component
                    .indices
                    .iter()
                    .zip(&node.array_dimensions)
                    .any(|(index, axis)| axis.count.is_none_or(|count| *index >= count))
            {
                return Err(Error::Index);
            }
        }
        Ok(ResolvedField {
            device,
            logical_node,
            root,
            node,
            functional_constraint: path.functional_constraint,
            path: path.path,
        })
    }
}

impl ResolvedField<'_, '_> {
    /// Steps are relative to the top DO's FC-specific type, preserving root-array selection.
    pub fn steps(&self) -> impl Iterator<Item = Step<'_>> {
        self.path[0].indices.iter().copied().map(Step::Index).chain(
            self.path.iter().skip(1).flat_map(|component| {
                iter::once(Step::Component(component.name.as_ref()))
                    .chain(component.indices.iter().copied().map(Step::Index))
            }),
        )
    }

    /// Passive scalar attributes are distinct from containers, whole arrays and CO services.
    pub fn value_constraint(&self) -> Result<FunctionalConstraint, Error> {
        if self
            .path
            .last()
            .is_some_and(|component| component.indices.len() != self.node.array_dimensions.len())
        {
            return Err(Error::WholeArray);
        }
        if !matches!(
            self.node.kind,
            NodeKind::Value(_) | NodeKind::Enumeration { .. }
        ) {
            return Err(Error::Value);
        }
        let constraint = self
            .functional_constraint
            .or(self.node.functional_constraint);
        if constraint.is_none() && self.node.constraint_mask.count_ones() > 1 {
            return Err(Error::AmbiguousConstraint);
        }
        constraint
            .filter(|constraint| {
                matches!(
                    constraint,
                    FunctionalConstraint::St
                        | FunctionalConstraint::Mx
                        | FunctionalConstraint::Sp
                        | FunctionalConstraint::Sv
                        | FunctionalConstraint::Cf
                        | FunctionalConstraint::Dc
                        | FunctionalConstraint::Ex
                        | FunctionalConstraint::Sr
                        | FunctionalConstraint::Bl
                        | FunctionalConstraint::Or
                )
            })
            .ok_or(Error::Value)
    }

    /// Companion fields share their exact FCD and all common indexed ancestors.
    fn companion(&self, other: &Self) -> Result<(), Error> {
        if !ptr::eq(self.device, other.device)
            || !ptr::eq(self.logical_node, other.logical_node)
            || !ptr::eq(self.root, other.root)
            || self.value_constraint()? != other.value_constraint()?
        {
            return Err(Error::FieldRelationship);
        }
        for (value, companion) in self.path.iter().zip(other.path) {
            if value.name != companion.name {
                break;
            }
            if value.indices != companion.indices {
                return Err(Error::FieldRelationship);
            }
        }
        Ok(())
    }
}

/// Explicit semantic fields, with source declarations retained separately from observations.
pub struct ReadBinding<'model, 'input> {
    /// Requested logical value, without narrowing or guessed defaults.
    pub value: ResolvedField<'model, 'input>,
    /// Explicit source quality; absent does not imply a synthesized good source quality.
    pub quality: Option<ResolvedField<'model, 'input>>,
    /// Explicit source time, distinct from host receipt time.
    pub source_time: Option<ResolvedField<'model, 'input>>,
}

impl<'model, 'input> ReadBinding<'model, 'input> {
    /// Validate the entire relationship before returning a binding.
    pub fn new(
        server: &'model Server,
        value: FieldPath<'input>,
        quality: Option<FieldPath<'input>>,
        source_time: Option<FieldPath<'input>>,
    ) -> Result<Self, Error> {
        let value = server.resolve(value)?;
        value.value_constraint()?;
        let quality = quality.map(|path| server.resolve(path)).transpose()?;
        if let Some(quality) = &quality {
            value.companion(quality)?;
            if !matches!(
                quality.node.kind,
                NodeKind::Value(
                    ValueType::Declared(BasicType::Quality)
                        | ValueType::Observed(MmsScalar::BitString(13 | -13))
                )
            ) {
                return Err(Error::FieldType);
            }
        }
        let source_time = source_time.map(|path| server.resolve(path)).transpose()?;
        if let Some(time) = &source_time {
            value.companion(time)?;
            if !matches!(
                time.node.kind,
                NodeKind::Value(
                    ValueType::Declared(BasicType::Timestamp)
                        | ValueType::Observed(MmsScalar::UtcTime)
                )
            ) {
                return Err(Error::FieldType);
            }
        }
        Ok(Self {
            value,
            quality,
            source_time,
        })
    }
}

/// Actual MMS base variable and literal selector path for one ordered data-set slot.
/// The selection borrows native declarations and never expands an array.
pub struct MemberBinding<'a> {
    /// Effective MMS domain from the compiled declaration.
    pub domain: &'a str,
    /// Bounded base item up to and including the first selected array declaration.
    pub item: &'a str,
    /// Unnamed single-path AlternateAccess, empty only for the complete variable.
    pub selection: Vec<Step<'a>>,
}

impl DataSetMember {
    /// Validate and borrow the single-path projection supported by the report adapter.
    /// The immutable model retains richer access trees even when this projection is unavailable.
    pub fn binding(&self) -> Result<MemberBinding<'_>, Error> {
        let ObjectName::Domain { domain, item } = &self.variable.name else {
            return Err(Error::MemberAccess);
        };
        if domain.is_empty() || domain.len() > 255 || item.is_empty() || item.len() > 255 {
            return Err(Error::ReferenceLimit);
        }
        let mut selection = Vec::new();
        let mut current = self.variable.alternate_access.as_ref();
        while let Some(access) = current {
            let [entry] = access.entries.as_slice() else {
                return Err(Error::MemberAccess);
            };
            if entry.component_name.is_some() || selection.len() == 64 {
                return Err(Error::MemberAccess);
            }
            let step = match &entry.selection {
                Selection::Component(name) if !name.is_empty() && name.len() <= 255 => {
                    Step::Component(name)
                }
                Selection::Index(index) => Step::Index(*index),
                _ => return Err(Error::MemberAccess),
            };
            selection
                .try_reserve(1)
                .map_err(|_| Error::ReferenceLimit)?;
            selection.push(step);
            current = entry.nested.as_ref();
        }
        Ok(MemberBinding {
            domain,
            item,
            selection,
        })
    }
}

impl Display for MemberBinding<'_> {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        write!(output, "{}/{}", self.domain, self.item)?;
        for step in &self.selection {
            match step {
                Step::Component(name) => write!(output, "${name}")?,
                Step::Index(index) => write!(output, "({index})")?,
            }
        }
        Ok(())
    }
}

impl MemberBinding<'_> {
    /// Check a concrete semantic field against the native slot's owner and ancestor selection.
    pub fn contains(&self, field: &ResolvedField<'_, '_>) -> Result<bool, Error> {
        let mut parts = self.item.split('$');
        let node = parts.next().ok_or(Error::ReferenceLimit)?;
        let constraint: FunctionalConstraint = parts
            .next()
            .ok_or(Error::ReferenceLimit)?
            .parse()
            .map_err(|_| Error::MemberAccess)?;
        if self.domain != field.device.domain.as_ref()
            || node != field.logical_node.name.as_ref()
            || constraint != field.value_constraint()?
        {
            return Ok(false);
        }
        let mut position = 0usize;
        for name in parts {
            if position > 0 && !field.path[position - 1].indices.is_empty() {
                return Ok(false);
            }
            if field
                .path
                .get(position)
                .is_none_or(|part| part.name.as_ref() != name)
            {
                return Ok(false);
            }
            position += 1;
        }
        if position == 0 || position > 64 {
            return Err(Error::ReferenceLimit);
        }
        let mut axis = 0usize;
        for step in &self.selection {
            match step {
                Step::Component(name) => {
                    if field
                        .path
                        .get(position - 1)
                        .is_some_and(|part| part.indices.len() != axis)
                    {
                        return Ok(false);
                    }
                    if field
                        .path
                        .get(position)
                        .is_none_or(|part| part.name.as_ref() != *name)
                    {
                        return Ok(false);
                    }
                    position += 1;
                    axis = 0;
                }
                Step::Index(index) => {
                    if field
                        .path
                        .get(position - 1)
                        .is_none_or(|part| part.indices.get(axis) != Some(index))
                    {
                        return Ok(false);
                    }
                    axis += 1;
                }
            }
        }
        Ok(true)
    }
}

/// Exclude IEC status, control services and their policy attributes at every depth.
/// FC and an independently confirmed scalar type are additional requirements.
pub fn parameter_component(name: &str) -> bool {
    !matches!(
        name,
        "stVal"
            | "ctlVal"
            | "SBO"
            | "SBOw"
            | "Oper"
            | "Cancel"
            | "ctlModel"
            | "sboClass"
            | "sboTimeout"
            | "operTimeout"
            | "origin"
            | "ctlNum"
            | "Test"
            | "Check"
    )
}
