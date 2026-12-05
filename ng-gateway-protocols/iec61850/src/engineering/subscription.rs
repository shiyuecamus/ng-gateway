//! Explicit GOOSE declaration selection and complete observed member-type closure.
//!
//! A compiled plan proves exact selected ownership and ordered member/type evidence.
//! It does not grant edition/profile, namespace, simulation or authentication authority.

use super::{
    comparison::Status, member_relationship, work::Work, DataSet, GooseAddress, GooseControl,
    Server,
};
use crate::{
    engineering::{mapping::Rules, network::GooseNetwork},
    error::ProtocolError,
    mms::{
        alternate::Selection as AccessSelection,
        codec::VariableDefinition,
        model::{Limits as TypeLimits, Shape},
    },
};
use std::mem;

/// An exact source selection; no first AP, subnetwork, control or data-set fallback.
pub struct Selection<'a> {
    /// Actual effective domain of the GSEControl's LLN0 owner.
    pub domain: &'a str,
    /// Exact GSEControl name, independently scoped by its domain.
    pub control: &'a str,
    /// Explicit declared access point belonging to this server.
    pub access_point: &'a str,
    /// Explicit declared subnetwork containing this exact GSE binding.
    pub subnetwork: &'a str,
}

/// Construction work and retained complete types have independent cumulative budgets.
#[derive(Clone, Copy)]
pub struct Limits {
    /// Cumulative relationship, complete type-tree and selector traversal allowance.
    pub max_work: usize,
    /// Cumulative temporary and retained member-type construction policy.
    pub types: TypeLimits,
}

/// Borrowed immutable declaration/observation owners plus every retained ordered member type.
/// The caller must keep both source graphs and their memory admissions alive.
pub struct Plan<'model> {
    /// Complete source/type traversal work consumed under the caller's joined allowance.
    pub work_used: usize,
    /// Exact declaration owner; not a synthesized IED+ldInst alias.
    pub domain: &'model str,
    /// Original GSEControl, including independent GoID, ConfRev and security declarations.
    pub control: &'model GooseControl,
    /// Original network parameters and decimal timing declarations.
    pub address: &'model GooseAddress,
    /// Canonical explicit communication facts, with no publisher MAC or implicit VLAN tag.
    pub network: GooseNetwork,
    /// Ordered declared data-set members, including repeats and access selectors.
    pub declaration: &'model DataSet,
    /// Exact corresponding observed MMS data set; it is never substituted by SCL types.
    pub observation: &'model DataSet,
    /// Every complete observed type in original wire member order.
    pub members: Vec<Shape>,
    /// Complete abstract type relationships; Unknown is never runtime authority.
    pub relationships: Vec<Relationship>,
}

/// Abstract type/cardinality evidence, independently of order, packing and conformance.
#[derive(Clone, Copy, Debug)]
pub struct Relationship {
    /// Conflict dominates Unknown, and only all inspected facts can yield Agreement.
    pub status: Status,
    /// Actual compact schema facts inspected, without expanding array cardinalities.
    pub checked: usize,
    /// Facts whose relationship has not been established by these two models.
    pub unknown: usize,
}

impl<'model> Plan<'model> {
    /// Bind an exact declaration and observed data set before compiling any retained types.
    /// The host separately binds source digests/provenance, profile and activation authority.
    pub fn compile(
        declaration: &'model Server,
        observation: &'model Server,
        selection: Selection<'_>,
        mapping: Option<Rules>,
        limits: Limits,
        type_charge: &mut usize,
        checkpoint: &mut dyn FnMut() -> Result<(), ProtocolError>,
    ) -> Result<Self, ProtocolError> {
        if limits.types.max_bytes == 0 || limits.types.max_depth > 64 {
            return Err(ProtocolError::InvalidConfiguration(
                "GOOSE subscription construction policy",
            ));
        }
        let mut work = Work::new(limits.max_work, checkpoint)?;
        for value in [
            selection.domain,
            selection.control,
            selection.access_point,
            selection.subnetwork,
        ] {
            if value.is_empty()
                || value.len() > 255
                || !value.is_ascii()
                || value.bytes().any(|byte| byte.is_ascii_control())
            {
                return Err(invalid(
                    "subscription source selection is empty or unbounded",
                ));
            }
        }
        work.visit(declaration.access_points.len())?;
        if !declaration
            .access_points
            .iter()
            .any(|point| point.name.as_ref() == selection.access_point)
        {
            return Err(invalid(
                "access point does not belong to the selected declaration server",
            ));
        }
        work.index(declaration.logical_devices.len())?;
        let device = declaration
            .device(selection.domain)
            .ok_or_else(|| invalid("declared source domain is absent"))?;
        work.index(device.logical_nodes.len())?;
        let node = device
            .node("LLN0")
            .ok_or_else(|| invalid("source LLN0 declaration is absent"))?;
        work.visit(node.goose.len())?;
        let mut controls = node
            .goose
            .iter()
            .filter(|control| control.name.as_ref() == selection.control);
        let control = controls
            .next()
            .ok_or_else(|| invalid("selected GSEControl is absent"))?;
        if controls.next().is_some() {
            return Err(invalid("selected GSEControl identity is ambiguous"));
        }
        work.visit(control.addresses.len())?;
        let mut addresses = control.addresses.iter().filter(|address| {
            address.access_point.as_ref() == selection.access_point
                && address.subnetwork.as_ref() == selection.subnetwork
        });
        let address = addresses
            .next()
            .ok_or_else(|| invalid("selected GSEControl has no exact AP/subnetwork binding"))?;
        if addresses.next().is_some() {
            return Err(invalid("selected GSE network binding is ambiguous"));
        }
        let declared = control
            .data_set
            .and_then(|index| node.data_sets.get(index))
            .ok_or_else(|| invalid("selected GSEControl has no bound complete data set"))?;
        if control.conf_rev.is_none_or(|revision| revision == 0) {
            return Err(invalid(
                "selected GSEControl lacks a nonzero declared ConfRev",
            ));
        }
        work.index(observation.logical_devices.len())?;
        let observed_device = observation
            .device(&device.domain)
            .ok_or_else(|| invalid("observed source domain is absent"))?;
        work.index(observed_device.logical_nodes.len())?;
        let observed_node = observed_device
            .node(&node.name)
            .ok_or_else(|| invalid("observed data-set LN owner is absent"))?;
        work.visit(observed_node.data_sets.len())?;
        let mut sets = observed_node
            .data_sets
            .iter()
            .filter(|set| set.name == declared.name);
        let observed = sets
            .next()
            .ok_or_else(|| invalid("selected data set has no actual MMS observation"))?;
        if sets.next().is_some() || observed.observed_deletable.is_none() {
            return Err(invalid(
                "data-set observation is ambiguous or not captured MMS evidence",
            ));
        }
        work.visit(declared.members.len())?;
        if declared.members.len() != observed.members.len() {
            return Err(invalid("declared and observed ordered members differ, including repeated positions or selectors"));
        }
        for (declared, actual) in declared.members.iter().zip(&observed.members) {
            if !same_member(
                &declared.variable,
                &actual.variable,
                &mut work,
                limits.types.max_depth,
            )? {
                return Err(invalid("declared and observed ordered members differ, including repeated positions or selectors"));
            }
        }
        let members =
            observed.compile_member_shapes(observation, limits.types, type_charge, &mut work)?;
        let relationship_bytes = members
            .len()
            .checked_mul(mem::size_of::<Relationship>())
            .ok_or(ProtocolError::AllocationFailed)?;
        *type_charge = type_charge
            .checked_add(relationship_bytes)
            .filter(|bytes| *bytes <= limits.types.max_bytes)
            .ok_or(ProtocolError::LimitExceeded {
                resource: "engineering member relationship bytes",
                limit: limits.types.max_bytes,
            })?;
        let mut relationships = Vec::new();
        relationships
            .try_reserve_exact(members.len())
            .map_err(|_| ProtocolError::AllocationFailed)?;
        for (member, shape) in declared.members.iter().zip(&members) {
            let relationship = member_relationship::assess(
                &member.variable,
                declaration,
                shape,
                mapping,
                limits.types.max_depth,
                &mut work,
            )?;
            if relationship.status == Status::Conflict {
                return Err(invalid(
                    "declared and observed complete member types conflict",
                ));
            }
            relationships.push(relationship);
        }
        let network = address.network_with_work(&mut work)?;
        work.finish()?;
        Ok(Self {
            work_used: work.consumed(),
            domain: &device.domain,
            control,
            address,
            network,
            declaration: declared,
            observation: observed,
            members,
            relationships,
        })
    }
}

/// Inspect selectors iteratively under the same source relationship-work quota.
fn same_member(
    declared: &VariableDefinition<'_>,
    observed: &VariableDefinition<'_>,
    work: &mut Work<'_>,
    maximum_depth: usize,
) -> Result<bool, ProtocolError> {
    work.visit(1)?;
    if declared.name != observed.name {
        return Ok(false);
    }
    let (mut left, mut right) = (
        declared.alternate_access.as_ref(),
        observed.alternate_access.as_ref(),
    );
    let mut depth = 0usize;
    loop {
        match (left, right) {
            (None, None) => return Ok(true),
            (Some(left_access), Some(right_access)) => {
                depth += 1;
                if depth > maximum_depth {
                    return Err(invalid("member selector exceeds the qualified type depth"));
                }
                work.visit(left_access.entries.len())?;
                work.visit(right_access.entries.len())?;
                let ([left_entry], [right_entry]) = (
                    left_access.entries.as_slice(),
                    right_access.entries.as_slice(),
                ) else {
                    return Err(invalid(
                        "aggregate member selection requires a separately qualified profile",
                    ));
                };
                if left_entry.component_name.is_some() || right_entry.component_name.is_some() {
                    return Err(invalid(
                        "named member selection requires a separately qualified profile",
                    ));
                }
                let equal = match (&left_entry.selection, &right_entry.selection) {
                    (AccessSelection::Component(left), AccessSelection::Component(right)) => {
                        left == right
                    }
                    (AccessSelection::Index(left), AccessSelection::Index(right)) => left == right,
                    (AccessSelection::Component(_), AccessSelection::Index(_))
                    | (AccessSelection::Index(_), AccessSelection::Component(_)) => false,
                    _ => {
                        return Err(invalid(
                            "range member selection requires a separately qualified profile",
                        ))
                    }
                };
                if !equal {
                    return Ok(false);
                }
                left = left_entry.nested.as_ref();
                right = right_entry.nested.as_ref();
            }
            _ => return Ok(false),
        }
    }
}

fn invalid(reason: &'static str) -> ProtocolError {
    ProtocolError::InvalidSchema {
        layer: "GOOSE subscription evidence",
        reason,
    }
}
