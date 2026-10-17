//! Complete abstract declaration/type relationships, without deriving a wire layout.

use super::{
    comparison::{self, Status},
    subscription::Relationship,
    work::Work,
    BasicType, DataNode, FunctionalConstraint, MmsScalar, NodeKind, Server, ValueType,
};
use crate::{
    error::ProtocolError,
    mms::{
        alternate::Selection,
        codec::{ObjectName, VariableDefinition},
        model::Shape,
    },
};

/// A concrete selection borrows its declared node and remaining compact array axes.
#[derive(Clone, Copy)]
struct Cursor<'a> {
    node: &'a DataNode,
    fc: FunctionalConstraint,
    axis: usize,
    uncertain: bool,
}

impl<'a> Cursor<'a> {
    /// SCL axes are declaration evidence; no observed FC projection is synthesized.
    fn dimensions(self, work: &mut Work<'_>) -> Result<&'a [super::ArrayDimension], ProtocolError> {
        work.visit(1)?;
        if !self.node.has_constraint(self.fc) {
            return Err(invalid("declared member lacks its FC"));
        }
        Ok(&self.node.array_dimensions)
    }

    /// Consume only explicit components and concrete indices; unknown bounds stay unknown.
    fn step(self, step: Selection<'_>, work: &mut Work<'_>) -> Result<Self, ProtocolError> {
        let dimensions = self.dimensions(work)?;
        match step {
            Selection::Index(index) => {
                let dimension = dimensions
                    .get(self.axis)
                    .ok_or_else(|| invalid("declared member index selects a scalar"))?;
                if dimension.count.is_some_and(|count| index >= count) {
                    return Err(invalid("declared member index exceeds its known axis"));
                }
                Ok(Self {
                    axis: self.axis + 1,
                    uncertain: self.uncertain || dimension.count.is_none(),
                    ..self
                })
            }
            Selection::Component(name) if self.axis == dimensions.len() => {
                work.index(self.node.children.len())?;
                let node = self
                    .node
                    .child(&name)
                    .filter(|node| node.has_constraint(self.fc))
                    .ok_or_else(|| invalid("declared member component is absent from its FC"))?;
                Ok(Self {
                    node,
                    axis: 0,
                    ..self
                })
            }
            _ => Err(invalid(
                "declared member requires explicit array selection before a component",
            )),
        }
    }
}

/// Inspect one entire member under the same source relationship/type work allowance.
pub(super) fn assess(
    variable: &VariableDefinition<'_>,
    server: &Server,
    shape: &Shape,
    mapping: Option<super::mapping::Rules>,
    maximum_depth: usize,
    work: &mut Work<'_>,
) -> Result<Relationship, ProtocolError> {
    let ObjectName::Domain { domain, item } = &variable.name else {
        return Err(invalid("declared member has no exact domain"));
    };
    let mut parts = item.split('$');
    let ln = parts
        .next()
        .ok_or_else(|| invalid("declared member has no LN"))?;
    let fc = parts
        .next()
        .ok_or_else(|| invalid("declared member has no FC"))?
        .parse::<FunctionalConstraint>()
        .map_err(|_| invalid("declared member FC is invalid"))?;
    let object = parts
        .next()
        .ok_or_else(|| invalid("declared member has no object"))?;
    work.index(server.logical_devices.len())?;
    let device = server
        .device(domain)
        .ok_or_else(|| invalid("declared member domain is absent"))?;
    work.index(device.logical_nodes.len())?;
    let owner = device
        .node(ln)
        .ok_or_else(|| invalid("declared member LN is absent"))?;
    work.index(owner.objects.len())?;
    let node = owner
        .object(object)
        .filter(|node| node.has_constraint(fc))
        .ok_or_else(|| invalid("declared member object lacks its FC"))?;
    let mut cursor = Cursor {
        node,
        fc,
        axis: 0,
        uncertain: false,
    };
    let mut selected = 0usize;
    for part in parts {
        selected += 1;
        if selected > maximum_depth {
            return Err(invalid("declared member path exceeds depth policy"));
        }
        cursor = cursor.step(Selection::Component(part.into()), work)?;
    }
    let mut access = variable.alternate_access.as_ref();
    while let Some(current) = access {
        work.visit(current.entries.len())?;
        selected += 1;
        if selected > maximum_depth {
            return Err(invalid("declared member access exceeds depth policy"));
        }
        let [entry] = current.entries.as_slice() else {
            return Err(invalid(
                "aggregate declaration access requires a qualified profile",
            ));
        };
        if entry.component_name.is_some() {
            return Err(invalid(
                "named declaration access requires a qualified profile",
            ));
        }
        let step = match &entry.selection {
            Selection::Component(name) => Selection::Component(name.as_ref().into()),
            Selection::Index(index) => Selection::Index(*index),
            _ => {
                return Err(invalid(
                    "range declaration access requires a qualified profile",
                ))
            }
        };
        cursor = cursor.step(step, work)?;
        access = entry.nested.as_ref();
    }
    let mut result = Relationship {
        status: Status::Agreement,
        checked: 0,
        unknown: 0,
    };
    if cursor.uncertain {
        result.fact(Status::Unknown)?;
    }
    compare(cursor, shape, mapping, 0, maximum_depth, &mut result, work)?;
    Ok(result)
}

impl Relationship {
    /// Compare one complete declared FC root with the exact observed compact wire type.
    pub fn from_declaration(
        node: &DataNode,
        functional_constraint: FunctionalConstraint,
        shape: &Shape,
        mapping: Option<super::mapping::Rules>,
        maximum_depth: usize,
        work: &mut Work<'_>,
    ) -> Result<Self, ProtocolError> {
        let mut result = Self {
            status: Status::Agreement,
            checked: 0,
            unknown: 0,
        };
        compare(
            Cursor {
                node,
                fc: functional_constraint,
                axis: 0,
                uncertain: false,
            },
            shape,
            mapping,
            0,
            maximum_depth,
            &mut result,
            work,
        )?;
        Ok(result)
    }

    /// A known conflict cannot be masked by unrelated agreement or missing evidence.
    fn fact(&mut self, status: Status) -> Result<(), ProtocolError> {
        self.checked = self
            .checked
            .checked_add(1)
            .ok_or(ProtocolError::AllocationFailed)?;
        if status == Status::Unknown {
            self.unknown = self
                .unknown
                .checked_add(1)
                .ok_or(ProtocolError::AllocationFailed)?;
            if self.status == Status::Agreement {
                self.status = Status::Unknown;
            }
        } else if status == Status::Conflict {
            self.status = Status::Conflict;
        }
        Ok(())
    }
}

/// Compare every compact selected axis/component by evidence, not by guessed SCL wire order.
fn compare(
    cursor: Cursor<'_>,
    shape: &Shape,
    mapping: Option<super::mapping::Rules>,
    depth: usize,
    maximum_depth: usize,
    result: &mut Relationship,
    work: &mut Work<'_>,
) -> Result<(), ProtocolError> {
    work.visit(1)?;
    if depth > maximum_depth {
        return Err(invalid("member relationship exceeds depth policy"));
    }
    let dimensions = cursor.dimensions(work)?;
    if let Some(axis) = dimensions.get(cursor.axis) {
        let Shape::Array { count, element } = shape else {
            return result.fact(Status::Conflict);
        };
        result.fact(match axis.count {
            Some(expected) if expected as u64 == *count as u64 => Status::Agreement,
            Some(_) => Status::Conflict,
            None => Status::Unknown,
        })?;
        return compare(
            Cursor {
                axis: cursor.axis + 1,
                ..cursor
            },
            element,
            mapping,
            depth + 1,
            maximum_depth,
            result,
            work,
        );
    }
    match (&cursor.node.kind, shape) {
        (NodeKind::DataObject { .. } | NodeKind::Structure, Shape::Structure(fields)) => {
            work.visit(cursor.node.children.len())?;
            let declared_count = cursor
                .node
                .children
                .iter()
                .filter(|child| child.has_constraint(cursor.fc))
                .count();
            result.fact(if declared_count == fields.len() {
                Status::Agreement
            } else {
                Status::Conflict
            })?;
            for (name, field) in fields {
                work.visit(1)?;
                let Some(name) = name else {
                    result.fact(Status::Unknown)?;
                    continue;
                };
                work.named_index(cursor.node.children.len(), name)?;
                let Some(node) = cursor
                    .node
                    .child(name)
                    .filter(|node| node.has_constraint(cursor.fc))
                else {
                    result.fact(Status::Conflict)?;
                    continue;
                };
                compare(
                    Cursor {
                        node,
                        axis: 0,
                        ..cursor
                    },
                    field,
                    mapping,
                    depth + 1,
                    maximum_depth,
                    result,
                    work,
                )?;
            }
        }
        (
            NodeKind::Value(ValueType::Declared(BasicType::PhysicalCommunicationAddress)),
            Shape::Structure(_),
        ) => result.fact(Status::Unknown)?,
        (NodeKind::Value(ValueType::Declared(expected)), actual) => result.fact(
            MmsScalar::try_from(actual)
                .ok()
                .map_or(Status::Conflict, |actual| {
                    comparison::scalar(*expected, actual, mapping)
                }),
        )?,
        (NodeKind::Enumeration { values, .. }, actual) => {
            work.visit(values.len())?;
            result.fact(
                MmsScalar::try_from(actual)
                    .ok()
                    .map_or(Status::Conflict, |actual| {
                        comparison::enumeration(values, actual)
                    }),
            )?;
        }
        (NodeKind::Value(ValueType::Observed(_)), _) => result.fact(Status::Unknown)?,
        _ => result.fact(Status::Conflict)?,
    }
    Ok(())
}

/// A relationship error never manufactures a declaration or an activation permit.
fn invalid(reason: &'static str) -> ProtocolError {
    ProtocolError::InvalidSchema {
        layer: "GOOSE subscription evidence",
        reason,
    }
}
