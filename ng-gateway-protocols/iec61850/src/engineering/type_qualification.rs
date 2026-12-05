//! Complete declared/actual FC type closure without expanding array elements.

use super::{
    comparison::Status, subscription::Relationship, work::Work, FunctionalConstraint,
    LogicalDevice, Server,
};
use crate::{
    engineering::mapping::Rules,
    error::ProtocolError,
    mms::model::{Limits, Shape},
};
use std::mem::size_of;

/// One complete FCD relationship, including roots outside the selected data set.
pub struct Scope<'model> {
    /// Exact logical-node instance, borrowed from the retained source model.
    pub logical_node: &'model str,
    /// Complete top-level object root, without flattening child names.
    pub object: &'model str,
    /// The actual assessed FC projection; another FC cannot supply this type.
    pub functional_constraint: FunctionalConstraint,
    /// Complete compact type/cardinality facts, independent of namespace values.
    pub relationship: Relationship,
}

/// Exact complete type evidence retains unknown and conflicting scopes independently.
pub struct Assessment<'model> {
    /// Declared roots first in original order, followed by exact extra observed roots.
    pub scopes: Vec<Scope<'model>>,
    /// Actual consumed joined traversal allowance.
    pub work_used: usize,
    /// Retained descriptors plus peak complete-shape scratch, not a sum of expanded arrays.
    pub reserved_bytes: usize,
}

impl<'model> Assessment<'model> {
    /// Compare every actual declared FCD and preserve extra/missing source roots.
    pub fn compile(
        declaration: &'model LogicalDevice,
        observation: &'model Server,
        mapping: Option<Rules>,
        limits: Limits,
        maximum_work: usize,
        checkpoint: &mut dyn FnMut() -> Result<(), ProtocolError>,
    ) -> Result<Self, ProtocolError> {
        let mut work = Work::new(maximum_work, checkpoint)?;
        if limits.max_bytes == 0 || !(1..=64).contains(&limits.max_depth) {
            return Err(ProtocolError::InvalidConfiguration(
                "source type qualification bounds",
            ));
        }
        work.named_index(observation.logical_devices.len(), &declaration.domain)?;
        let observed = observation.device(&declaration.domain);
        let mut scopes = Vec::new();
        let mut retained = size_of::<Self>();
        if retained > limits.max_bytes {
            return Err(ProtocolError::LimitExceeded {
                resource: "source type assessment",
                limit: limits.max_bytes,
            });
        }
        let mut scratch = 0;
        let mut peak = retained;
        for node in &declaration.logical_nodes {
            work.named_index(
                observed.map_or(0, |device| device.logical_nodes.len()),
                &node.name,
            )?;
            let actual_node = observed.and_then(|device| device.node(&node.name));
            for object in &node.objects {
                work.named_index(
                    actual_node.map_or(0, |node| node.objects.len()),
                    &object.name,
                )?;
                let actual = actual_node.and_then(|node| node.object(&object.name));
                for fc in object.constraints() {
                    Self::reserve(&mut scopes, &mut retained, scratch, &mut peak, limits)?;
                    work.visit(1)?;
                    let relationship = match actual.filter(|actual| actual.has_constraint(fc)) {
                        Some(actual) => {
                            let available = limits.max_bytes.checked_sub(retained).ok_or(
                                ProtocolError::LimitExceeded {
                                    resource: "source type scratch",
                                    limit: limits.max_bytes,
                                },
                            )?;
                            let mut charged = 0;
                            let shape = Shape::from_observed(
                                actual,
                                fc,
                                Limits {
                                    max_bytes: available,
                                    ..limits
                                },
                                &mut charged,
                                &mut work,
                            )?;
                            scratch = scratch.max(charged);
                            peak = peak.max(
                                retained
                                    .checked_add(charged)
                                    .ok_or(ProtocolError::AllocationFailed)?,
                            );
                            Relationship::from_declaration(
                                object,
                                fc,
                                &shape,
                                mapping,
                                limits.max_depth,
                                &mut work,
                            )?
                        }
                        None => Relationship {
                            status: Status::DeclaredOnly,
                            checked: 1,
                            unknown: 1,
                        },
                    };
                    scopes.push(Scope {
                        logical_node: &node.name,
                        object: &object.name,
                        functional_constraint: fc,
                        relationship,
                    });
                }
            }
        }
        if let Some(actual) = observed {
            for node in &actual.logical_nodes {
                work.named_index(declaration.logical_nodes.len(), &node.name)?;
                let declared_node = declaration.node(&node.name);
                for object in &node.objects {
                    work.named_index(
                        declared_node.map_or(0, |node| node.objects.len()),
                        &object.name,
                    )?;
                    let expected = declared_node.and_then(|node| node.object(&object.name));
                    for fc in object.constraints() {
                        work.visit(1)?;
                        if expected.is_some_and(|expected| expected.has_constraint(fc)) {
                            continue;
                        }
                        Self::reserve(&mut scopes, &mut retained, scratch, &mut peak, limits)?;
                        scopes.push(Scope {
                            logical_node: &node.name,
                            object: &object.name,
                            functional_constraint: fc,
                            relationship: Relationship {
                                status: Status::ObservedOnly,
                                checked: 1,
                                unknown: 1,
                            },
                        });
                    }
                }
            }
        }
        work.finish()?;
        Ok(Self {
            scopes,
            work_used: work.consumed(),
            reserved_bytes: peak,
        })
    }

    /// Geometric descriptor capacity and simultaneous complete-root scratch share one allowance.
    fn reserve(
        scopes: &mut Vec<Scope<'model>>,
        retained: &mut usize,
        scratch: usize,
        peak: &mut usize,
        limits: Limits,
    ) -> Result<(), ProtocolError> {
        if scopes.len() == scopes.capacity() {
            let capacity = scopes
                .capacity()
                .checked_mul(2)
                .ok_or(ProtocolError::AllocationFailed)?
                .max(4);
            let bytes = capacity
                .checked_sub(scopes.capacity())
                .and_then(|count| count.checked_mul(size_of::<Scope<'model>>()))
                .ok_or(ProtocolError::AllocationFailed)?;
            let next = retained
                .checked_add(bytes)
                .filter(|next| {
                    next.checked_add(scratch)
                        .is_some_and(|total| total <= limits.max_bytes)
                })
                .ok_or(ProtocolError::LimitExceeded {
                    resource: "source type descriptors and scratch",
                    limit: limits.max_bytes,
                })?;
            let simultaneous = retained
                .checked_add(
                    capacity
                        .checked_mul(size_of::<Scope<'model>>())
                        .ok_or(ProtocolError::AllocationFailed)?,
                )
                .and_then(|bytes| bytes.checked_add(scratch))
                .filter(|bytes| *bytes <= limits.max_bytes)
                .ok_or(ProtocolError::LimitExceeded {
                    resource: "source type simultaneous descriptor growth",
                    limit: limits.max_bytes,
                })?;
            *peak = (*peak).max(simultaneous);
            scopes
                .try_reserve_exact(capacity - scopes.len())
                .map_err(|_| ProtocolError::AllocationFailed)?;
            *retained = next;
        }
        Ok(())
    }
}
