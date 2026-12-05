//! Actual EX read witnesses stay independent of declaration values and namespace qualification.

use super::{Limits, Selection};
use crate::{
    engineering::{
        work::Work, DataNode, FcProjection, FunctionalConstraint, LogicalNode, PathComponent,
        Server,
    },
    error::ProtocolError,
    mms::data::{AccessError, AccessResult, Data},
};
use std::ptr;

/// Complete EX type coverage is independent of read success and concrete value selection.
#[derive(Clone, Copy, Debug, Default)]
pub enum TypeEvidence<'a> {
    /// No complete actual EX type exists for this owner in the captured graph.
    #[default]
    Unobserved,
    /// A selected owner path is absent from the complete actual EX type.
    ScopeAbsent,
    /// The owner exists but this metadata field is absent from its actual EX projection.
    AttributeAbsent,
    /// A closed actual variable directory and complete type set prove this owner has no EX FCD.
    FunctionalConstraintAbsent,
    /// Actual native representation, including independent dimensions and packing.
    Present {
        node: &'a DataNode,
        projection: &'a FcProjection,
    },
}

/// One actual FCD Read result applies independently to every inspected metadata field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReadEvidence {
    #[default]
    Unobserved,
    Success,
    Failure(AccessError),
}

impl From<Option<&AccessResult<'_>>> for ReadEvidence {
    fn from(result: Option<&AccessResult<'_>>) -> Self {
        match result {
            None => Self::Unobserved,
            Some(AccessResult::Success(_)) => Self::Success,
            Some(AccessResult::Failure(error)) => Self::Failure(*error),
        }
    }
}

/// Value selection cannot manufacture an array position or hide independent type/read facts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SelectionEvidence {
    /// Actual type coverage cannot establish this owner path.
    #[default]
    Unavailable,
    /// Every requested owner axis is concrete and inside its actual bound.
    Concrete,
    /// At least one actual array axis has no selected position.
    Required,
    /// An excess or out-of-bound selector cannot address an actual value.
    Invalid,
}

/// Four independent facts; a failed read never erases a type and a missing field never erases failure.
#[derive(Clone, Copy, Debug, Default)]
pub struct State<'a> {
    pub type_evidence: TypeEvidence<'a>,
    pub read_evidence: ReadEvidence,
    pub selection: SelectionEvidence,
    /// Exact selected native Data, including non-namespace representations; no normalization occurs.
    pub value: Option<&'a Data<'static>>,
}

/// Four independently observed namespace fields from the same captured immutable model.
pub struct Evidence<'a> {
    pub ld: State<'a>,
    pub ln: State<'a>,
    pub data: State<'a>,
    pub cdc: State<'a>,
    pub work_used: usize,
}

impl Server {
    /// Resolve one exact concrete object path using EX wire order rather than union child order.
    pub fn namespace_observations(
        &self,
        selection: Selection<'_>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), ProtocolError>,
    ) -> Result<Evidence<'_>, ProtocolError> {
        if selection.object.is_empty() || limits.max_depth == 0 || limits.max_depth > 64 {
            return Err(ProtocolError::InvalidConfiguration(
                "namespace observation selection",
            ));
        }
        let mut work = Work::new(limits.max_work, checkpoint)?;
        work.visit(selection.domain.len() + selection.logical_node.len())?;
        work.visit(
            selection.domain.len().saturating_mul(
                (usize::BITS - self.logical_devices.len().leading_zeros()) as usize,
            ),
        )?;
        let Some(device) = self.device(selection.domain) else {
            work.finish()?;
            return Ok(Evidence {
                ld: State::default(),
                ln: State::default(),
                data: State::default(),
                cdc: State::default(),
                work_used: work.consumed(),
            });
        };
        work.visit(
            selection.logical_node.len().saturating_mul(
                (usize::BITS - device.logical_nodes.len().leading_zeros()) as usize,
            ),
        )?;
        let node = device.node(selection.logical_node);
        work.visit((usize::BITS - device.logical_nodes.len().leading_zeros()) as usize * 4)?;
        let zero = device.node("LLN0");
        let directory_complete = device.observed_directory.is_some();
        let ld = plate(
            zero,
            "ldNs",
            directory_complete,
            limits.max_depth,
            &mut work,
        )?;
        let ln = plate(
            node,
            "lnNs",
            directory_complete,
            limits.max_depth,
            &mut work,
        )?;
        work.visit(
            selection.object[0]
                .name
                .len()
                .saturating_mul(node.map_or(0, |node| {
                    (usize::BITS - node.objects.len().leading_zeros()) as usize
                })),
        )?;
        let root = node.and_then(|node| node.object(&selection.object[0].name));
        let data = read(
            root,
            selection.object,
            "dataNs",
            directory_complete,
            limits.max_depth,
            &mut work,
        )?;
        let cdc = read(
            root,
            selection.object,
            "cdcNs",
            directory_complete,
            limits.max_depth,
            &mut work,
        )?;
        work.finish()?;
        Ok(Evidence {
            ld,
            ln,
            data,
            cdc,
            work_used: work.consumed(),
        })
    }
}

fn plate<'a>(
    node: Option<&'a LogicalNode>,
    field: &str,
    directory_complete: bool,
    max_depth: usize,
    work: &mut Work<'_>,
) -> Result<State<'a>, ProtocolError> {
    match node {
        None => Ok(State::default()),
        Some(node) => {
            work.visit((usize::BITS - node.objects.len().leading_zeros()) as usize * 6)?;
            read(
                node.object("NamPlt"),
                &[],
                field,
                directory_complete,
                max_depth,
                work,
            )
        }
    }
}

fn read<'a>(
    root: Option<&'a DataNode>,
    path: &[PathComponent],
    field: &str,
    directory_complete: bool,
    max_depth: usize,
    work: &mut Work<'_>,
) -> Result<State<'a>, ProtocolError> {
    work.visit(1)?;
    let Some(mut node) = root else {
        return Ok(State::default());
    };
    work.visit(node.projections.len())?;
    if !node.has_constraint(FunctionalConstraint::Ex)
        || !node
            .projections
            .iter()
            .any(|projection| projection.functional_constraint == FunctionalConstraint::Ex)
    {
        if directory_complete {
            return absent_constraint(node, path, max_depth, work);
        }
        return Ok(State::default());
    }
    work.visit(1 + node.observed_reads.len())?;
    let result = node
        .observed_reads
        .iter()
        .find(|read| read.functional_constraint == FunctionalConstraint::Ex)
        .map(|read| &read.result);
    let mut value = match result {
        Some(AccessResult::Success(value)) => Some(value),
        _ => None,
    };
    let mut state = State {
        read_evidence: ReadEvidence::from(result),
        selection: SelectionEvidence::Concrete,
        ..State::default()
    };
    if path.is_empty() && !node.array_dimensions.is_empty() {
        state.selection = SelectionEvidence::Required;
        value = None;
    }
    let mut depth = 0usize;
    for (position, component) in path.iter().enumerate() {
        work.visit(1 + component.name.len() + component.indices.len())?;
        if position > 0 {
            let Some((child, child_value)) = child(node, value, &component.name, work)? else {
                state.type_evidence = TypeEvidence::ScopeAbsent;
                if state.selection != SelectionEvidence::Invalid {
                    state.selection = SelectionEvidence::Unavailable;
                }
                return Ok(state);
            };
            node = child;
            value = child_value;
        }
        depth = depth.saturating_add(1 + component.indices.len());
        if depth > max_depth {
            return Err(ProtocolError::LimitExceeded {
                resource: "namespace observation depth",
                limit: max_depth,
            });
        }
        if component.indices.len() > node.array_dimensions.len() {
            state.selection = SelectionEvidence::Invalid;
            value = None;
        } else if component.indices.len() < node.array_dimensions.len() {
            if state.selection != SelectionEvidence::Invalid {
                state.selection = SelectionEvidence::Required;
            }
            value = None;
        }
        for (index, axis) in component.indices.iter().zip(&node.array_dimensions) {
            work.visit(1)?;
            if axis.count.is_none_or(|count| *index >= count) {
                state.selection = SelectionEvidence::Invalid;
                value = None;
            }
            if let Some(actual) = value {
                let Data::Array(values) = actual else {
                    return Err(ProtocolError::InvalidValue(
                        "captured namespace owner value differs from its actual array type",
                    ));
                };
                value = values.get(*index as usize);
                if value.is_none() {
                    return Err(ProtocolError::InvalidValue(
                        "captured namespace array lacks its typed position",
                    ));
                }
            }
        }
    }
    let Some((node, value)) = child(node, value, field, work)? else {
        state.type_evidence = TypeEvidence::AttributeAbsent;
        return Ok(state);
    };
    work.visit(node.projections.len())?;
    let projection = node
        .projections
        .iter()
        .find(|projection| projection.functional_constraint == FunctionalConstraint::Ex)
        .ok_or(ProtocolError::InvalidValue(
            "namespace field lost its actual EX type projection",
        ))?;
    state.type_evidence = TypeEvidence::Present { node, projection };
    if state.selection == SelectionEvidence::Concrete {
        state.value = value;
    }
    Ok(state)
}

/// Directory absence proves no EX value exists; it never manufactures a successful Read.
fn absent_constraint<'model>(
    mut node: &'model DataNode,
    path: &[PathComponent],
    max_depth: usize,
    work: &mut Work<'_>,
) -> Result<State<'model>, ProtocolError> {
    let mut state = State {
        type_evidence: TypeEvidence::FunctionalConstraintAbsent,
        selection: SelectionEvidence::Concrete,
        ..State::default()
    };
    if path.is_empty() && !node.array_dimensions.is_empty() {
        state.selection = SelectionEvidence::Required;
    }
    let mut depth = 0usize;
    for (position, part) in path.iter().enumerate() {
        work.visit(part.name.len() + part.indices.len() + 1)?;
        if position > 0 {
            work.named_index(node.children.len(), &part.name)?;
            let Some(child) = node.child(&part.name) else {
                state.type_evidence = TypeEvidence::ScopeAbsent;
                state.selection = SelectionEvidence::Unavailable;
                return Ok(state);
            };
            node = child;
        }
        depth = depth.saturating_add(part.indices.len() + 1);
        if depth > max_depth {
            return Err(ProtocolError::LimitExceeded {
                resource: "directory-absent namespace path depth",
                limit: max_depth,
            });
        }
        work.visit(node.array_dimensions.len() + 1)?;
        if part.indices.len() > node.array_dimensions.len() {
            state.selection = SelectionEvidence::Invalid;
        } else if part.indices.len() < node.array_dimensions.len()
            && state.selection != SelectionEvidence::Invalid
        {
            state.selection = SelectionEvidence::Required;
        }
        if part
            .indices
            .iter()
            .zip(&node.array_dimensions)
            .any(|(index, axis)| axis.count.is_none_or(|count| *index >= count))
        {
            state.selection = SelectionEvidence::Invalid;
        }
    }
    Ok(state)
}

/// A semantic union index must be remapped through the actual EX component ordering.
fn child<'a>(
    node: &'a DataNode,
    value: Option<&'a Data<'static>>,
    name: &str,
    work: &mut Work<'_>,
) -> Result<Option<(&'a DataNode, Option<&'a Data<'static>>)>, ProtocolError> {
    work.visit(
        name.len()
            .saturating_mul((usize::BITS - node.children.len().leading_zeros()) as usize)
            + node.projections.len(),
    )?;
    let Some(child) = node.child(name) else {
        return Ok(None);
    };
    let Some(projection) = node
        .projections
        .iter()
        .find(|projection| projection.functional_constraint == FunctionalConstraint::Ex)
    else {
        return Ok(None);
    };
    work.visit(projection.child_order.len())?;
    let Some(position) = projection
        .child_order
        .iter()
        .position(|index| ptr::eq(&node.children[*index], child))
    else {
        return Ok(None);
    };
    let value = match value {
        Some(Data::Structure(values)) => values.get(position),
        Some(_) => {
            return Err(ProtocolError::InvalidValue(
                "namespace read is not the captured EX structure",
            ))
        }
        None => None,
    };
    Ok(Some((child, value)))
}
