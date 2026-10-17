//! Complete ordered value types compiled from FC-specific observation evidence.

use super::{
    work::Work, DataNode, DataSet, FunctionalConstraint, MmsScalar, NodeKind, Server, ValueType,
};
use crate::{
    error::ProtocolError,
    mms::{
        alternate::Selection,
        codec::{ObjectName, TypeSpecification, VariableDefinition},
        model::{Limits, Shape, Step},
    },
};
use std::{collections::HashSet, mem::size_of, sync::Arc};

/// A missing projection is unknown evidence, never an inferred SCL wire layout.
fn invalid(reason: &'static str) -> ProtocolError {
    ProtocolError::InvalidSchema {
        layer: "engineering member types",
        reason,
    }
}

/// Admit final types and temporary name-validation storage before allocation.
fn charge(used: &mut usize, bytes: usize, limits: Limits) -> Result<(), ProtocolError> {
    let next = used
        .checked_add(bytes)
        .filter(|next| *next <= limits.max_bytes)
        .ok_or(ProtocolError::LimitExceeded {
            resource: "engineering member type bytes",
            limit: limits.max_bytes,
        })?;
    *used = next;
    Ok(())
}

/// Build actual FC projections directly; no intermediate owned descriptor graph is copied.
fn observed_shape(
    node: &DataNode,
    fc: FunctionalConstraint,
    limits: Limits,
    charged: &mut usize,
    depth: usize,
    work: &mut Work<'_>,
) -> Result<Shape, ProtocolError> {
    work.visit(node.projections.len() + 1)?;
    let projection = node
        .projections
        .iter()
        .find(|projection| projection.functional_constraint == fc)
        .ok_or_else(|| invalid("member lacks its actual FC-specific type projection"))?;
    let inner_depth = depth
        .checked_add(projection.array_dimensions.len())
        .filter(|depth| *depth <= limits.max_depth)
        .ok_or_else(|| invalid("member type exceeds nesting policy"))?;
    let mut shape = match &node.kind {
        NodeKind::Value(ValueType::Observed(scalar)) => {
            Shape::compile(&TypeSpecification::from(*scalar), limits, charged)?
        }
        NodeKind::Structure | NodeKind::DataObject { .. } => {
            let packed = projection
                .structure_packed
                .ok_or_else(|| invalid("structure packing was not observed"))?;
            if packed {
                return Err(invalid("packed observed structures are unsupported"));
            }
            work.visit(projection.child_order.len())?;
            charge(charged, size_of::<Shape>(), limits)?;
            charge(
                charged,
                projection
                    .child_order
                    .len()
                    .checked_mul(size_of::<(Option<Arc<str>>, Shape)>() + 32)
                    .ok_or(ProtocolError::AllocationFailed)?,
                limits,
            )?;
            let mut fields = Vec::new();
            fields
                .try_reserve_exact(projection.child_order.len())
                .map_err(|_| ProtocolError::AllocationFailed)?;
            let mut names = HashSet::new();
            names
                .try_reserve(projection.child_order.len())
                .map_err(|_| ProtocolError::AllocationFailed)?;
            for index in &projection.child_order {
                work.visit(1)?;
                let child = node
                    .children
                    .get(*index)
                    .ok_or_else(|| invalid("invalid FC component cursor"))?;
                if child.name.is_empty()
                    || child.name.len() > 255
                    || !child.name.is_ascii()
                    || child.name.bytes().any(|byte| byte.is_ascii_control())
                    || !names.insert(child.name.as_ref())
                {
                    return Err(invalid("invalid or duplicate observed component name"));
                }
                charge(charged, child.name.len(), limits)?;
                fields.push((
                    Some(Arc::<str>::from(child.name.as_ref())),
                    observed_shape(child, fc, limits, charged, inner_depth + 1, work)?,
                ));
            }
            Shape::Structure(fields)
        }
        _ => {
            return Err(invalid(
                "declared or unresolved member type is not observed wire evidence",
            ))
        }
    };
    for dimension in projection.array_dimensions.iter().rev() {
        work.visit(1)?;
        let elements = dimension
            .count
            .filter(|count| *count > 0 && *count <= limits.max_array_elements)
            .ok_or_else(|| invalid("array cardinality is unknown or exceeds policy"))?;
        let packed = dimension
            .packed
            .ok_or_else(|| invalid("array packing was not observed"))?;
        if packed {
            return Err(invalid("packed observed arrays are unsupported"));
        }
        charge(charged, size_of::<Shape>(), limits)?;
        shape = Shape::Array {
            count: usize::try_from(elements).map_err(|_| invalid("array size overflow"))?,
            element: Box::new(shape),
        };
    }
    Ok(shape)
}

impl Shape {
    /// Compile a complete observed FCD, including every unselected sibling and exact FC order.
    /// Every visited sibling and retained type shares the caller's work and byte quotas.
    pub fn from_observed(
        node: &DataNode,
        fc: FunctionalConstraint,
        limits: Limits,
        charged: &mut usize,
        work: &mut Work<'_>,
    ) -> Result<Self, ProtocolError> {
        if limits.max_depth > 64 || limits.max_bytes == 0 {
            return Err(ProtocolError::InvalidConfiguration(
                "engineering member type policy",
            ));
        }
        observed_shape(node, fc, limits, charged, 0, work)
    }

    /// Move the selected subtree out of a fully checked root without cloning type graphs.
    pub fn into_selected<'a>(
        mut self,
        path: impl IntoIterator<Item = Step<'a>>,
        work: &mut Work<'_>,
    ) -> Result<Self, ProtocolError> {
        for step in path {
            work.visit(1)?;
            self = match (self, step) {
                (Self::Structure(mut fields), Step::Component(name)) => {
                    work.visit(fields.len())?;
                    let index = fields
                        .iter()
                        .position(|(field, _)| field.as_deref() == Some(name))
                        .ok_or_else(|| {
                            invalid("member component is absent from its observed projection")
                        })?;
                    fields.swap_remove(index).1
                }
                (Self::Array { count, element }, Step::Index(index))
                    if (index as u64) < count as u64 =>
                {
                    *element
                }
                _ => {
                    return Err(invalid(
                        "member access differs from its complete observed type",
                    ))
                }
            };
        }
        Ok(self)
    }
}

impl DataSet {
    /// Compile every ordered member, retaining repetitions and rejecting any unknown type.
    /// This proves type closure only; source identity, profile and delivery remain separate gates.
    pub fn compile_member_shapes(
        &self,
        server: &Server,
        limits: Limits,
        charged: &mut usize,
        work: &mut Work<'_>,
    ) -> Result<Vec<Shape>, ProtocolError> {
        work.visit(self.members.len())?;
        if self.members.is_empty() || self.members.len() > 4096 {
            return Err(ProtocolError::InvalidConfiguration(
                "complete data-set member count",
            ));
        }
        charge(
            charged,
            self.members
                .len()
                .checked_mul(size_of::<Shape>())
                .ok_or(ProtocolError::AllocationFailed)?,
            limits,
        )?;
        let mut shapes = Vec::new();
        shapes
            .try_reserve_exact(self.members.len())
            .map_err(|_| ProtocolError::AllocationFailed)?;
        for member in &self.members {
            shapes.push(member_shape(
                &member.variable,
                server,
                limits,
                charged,
                work,
            )?);
        }
        work.finish()?;
        Ok(shapes)
    }
}

/// Resolve the actual base FCD first, then consume its native component and access paths.
fn member_shape(
    variable: &VariableDefinition<'_>,
    server: &Server,
    limits: Limits,
    charged: &mut usize,
    work: &mut Work<'_>,
) -> Result<Shape, ProtocolError> {
    let ObjectName::Domain { domain, item } = &variable.name else {
        return Err(invalid("member lacks a domain-specific owner"));
    };
    if domain.len() > 255 || item.len() > 255 {
        return Err(invalid("member reference exceeds policy"));
    }
    let mut parts = item.split('$');
    let ln = parts
        .next()
        .ok_or_else(|| invalid("member lacks a logical node"))?;
    let fc = parts
        .next()
        .ok_or_else(|| invalid("member lacks a functional constraint"))?
        .parse::<FunctionalConstraint>()
        .map_err(|_| invalid("member has an unknown functional constraint"))?;
    let object = parts
        .next()
        .ok_or_else(|| invalid("member lacks a data object"))?;
    work.index(server.logical_devices.len())?;
    let device = server
        .device(domain)
        .ok_or_else(|| invalid("member root is absent from observed evidence"))?;
    work.index(device.logical_nodes.len())?;
    let owner = device
        .node(ln)
        .ok_or_else(|| invalid("member root is absent from observed evidence"))?;
    work.index(owner.objects.len())?;
    let node = owner
        .object(object)
        .ok_or_else(|| invalid("member root is absent from observed evidence"))?;
    let mut shape = Shape::from_observed(node, fc, limits, charged, work)?
        .into_selected(parts.map(Step::Component), work)?;
    let mut access = variable.alternate_access.as_ref();
    let mut depth = 0usize;
    while let Some(current) = access {
        work.visit(current.entries.len())?;
        depth += 1;
        if depth > limits.max_depth {
            return Err(invalid("member access exceeds nesting policy"));
        }
        let [entry] = current.entries.as_slice() else {
            return Err(invalid(
                "aggregate member access requires a qualified profile",
            ));
        };
        if entry.component_name.is_some() {
            return Err(invalid("named member access requires a qualified profile"));
        }
        let step = match &entry.selection {
            Selection::Component(name) => Step::Component(name),
            Selection::Index(index) => Step::Index(*index),
            _ => return Err(invalid("range member access requires a qualified profile")),
        };
        shape = shape.into_selected([step], work)?;
        access = entry.nested.as_ref();
    }
    Ok(shape)
}

impl TryFrom<&Shape> for MmsScalar {
    type Error = ProtocolError;

    /// Preserve every validated primitive constraint without creating SCL semantics.
    fn try_from(shape: &Shape) -> Result<Self, Self::Error> {
        Ok(match shape {
            Shape::Boolean => MmsScalar::Boolean,
            Shape::Bits(length) => MmsScalar::BitString(*length),
            Shape::Signed(width) => MmsScalar::Signed(*width),
            Shape::Unsigned(width) => MmsScalar::Unsigned(*width),
            Shape::Float32 => MmsScalar::FloatingPoint {
                format_width: 32,
                exponent_width: 8,
            },
            Shape::Float64 => MmsScalar::FloatingPoint {
                format_width: 64,
                exponent_width: 11,
            },
            Shape::Octets(length) => MmsScalar::OctetString(*length),
            Shape::Visible(length) => MmsScalar::VisibleString(*length),
            Shape::Utf8(length) => MmsScalar::MmsString(*length),
            Shape::BinaryTime(date) => MmsScalar::BinaryTime { date: *date },
            Shape::Utc => MmsScalar::UtcTime,
            Shape::Oid => MmsScalar::ObjectIdentifier,
            Shape::Array { .. } | Shape::Structure(_) => {
                return Err(ProtocolError::InvalidSchema {
                    layer: "engineering primitive descriptor",
                    reason: "container is not a primitive descriptor",
                })
            }
        })
    }
}
