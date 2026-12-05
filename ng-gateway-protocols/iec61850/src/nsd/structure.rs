//! Explicit iterative constructed-type traversal preserves complete original fields and one budget.

use super::{
    instance::{Enumeration, EnumerationRelationship},
    presence::{Assessment, Evidence, Instances, Observation, RuleSet, Scope, Usage},
    set::{Limits, NamespaceSet},
    Definition, Error, Kind,
};
use crate::{
    engineering::{BasicType, DataNode, FunctionalConstraint, NodeKind, ValueType},
    nsd::set::Budget,
};
use std::mem::size_of;

/// One complete original container and actual SCL structure, before visiting its children.
struct Frame<'declaration, 'original> {
    original: Definition<'original>,
    node: &'declaration DataNode,
    depth: usize,
    /// Exact original member supplying this service structure's type parameter.
    parameter: Option<Definition<'original>>,
}

/// Every field retains actual/original identity and independent typed relationships.
pub struct Field<'declaration, 'original> {
    /// Actual SCL BDA/DA, with compact array evidence.
    pub node: &'declaration DataNode,
    /// Exact original field whose actual owner resolves its type.
    pub original: Definition<'original>,
    /// Actual original type after explicit parameter and import resolution.
    pub resolved_type: Option<Definition<'original>>,
    /// Root children have depth one; nested structure fields retain their own level.
    pub depth: usize,
    /// Established type agreement; open/unsupported semantics remain None.
    pub type_agreement: Option<bool>,
    /// Explicit original FC comparison; None retains an unspecified inherited constraint.
    pub functional_constraint_agreement: Option<bool>,
    /// Declared array shape comparison, independently of cardinality/packing qualification.
    pub array_agreement: bool,
}

/// Recursive structure evidence is separate from runtime/profile/SCSM certification.
pub struct Declaration<'declaration, 'original> {
    /// Every actual field, including descendants, with its unchanged original owner.
    pub fields: Vec<Field<'declaration, 'original>>,
    /// Full original presence/group obligations at every container level.
    pub presence: Vec<Assessment<'original>>,
    /// Actual enum values retain full/subset/conflict/ambiguity relationships.
    pub enumerations: Vec<Enumeration<'declaration, 'original>>,
    /// At least one established primitive/FC/array/presence/enum fact conflicts.
    pub conflict: bool,
    /// At least one type, cardinality, presence or profile obligation remains unqualified.
    pub unresolved: bool,
    /// Complete cumulative original/scratch/result reservation.
    pub reserved_bytes: usize,
}

impl<'original> NamespaceSet<'original> {
    /// Traverse complete actual fields against exact original types without recursive expansion.
    /// Namespace originals and all intermediate scopes share one caller budget and final fence.
    pub fn assess_structure<'declaration>(
        &self,
        original: Definition<'original>,
        declaration: &'declaration DataNode,
        rules: RuleSet,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Declaration<'declaration, 'original>, Error> {
        let mut budget = self.assessment_budget(limits, checkpoint)?;
        budget.charge(size_of::<Declaration<'declaration, 'original>>())?;
        self.assess_structure_with_budget(original, declaration, rules, 1, None, &mut budget)
    }

    /// Traverse all descendants inside the joined caller's complete authority envelope.
    pub(super) fn assess_structure_with_budget<'declaration>(
        &self,
        original: Definition<'original>,
        declaration: &'declaration DataNode,
        rules: RuleSet,
        initial_depth: usize,
        parameter: Option<Definition<'original>>,
        budget: &mut Budget<'_>,
    ) -> Result<Declaration<'declaration, 'original>, Error> {
        let limits = budget.limits;
        let mut frames = Vec::new();
        budget.push(
            &mut frames,
            Frame {
                original,
                node: declaration,
                depth: initial_depth,
                parameter,
            },
        )?;
        let mut fields = Vec::new();
        let mut presence = Vec::new();
        let mut enumerations = Vec::new();
        let mut conflict = false;
        let mut unresolved = false;
        while let Some(frame) = frames.pop() {
            budget.spend(1)?;
            if frame.depth > limits.max_depth {
                return Err(Error::Capacity {
                    resource: "constructed declaration depth",
                    limit: limits.max_depth,
                });
            }
            if !matches!(
                frame.original.kind(),
                Kind::ConstructedAttribute
                    | Kind::ServiceConstructedAttribute
                    | Kind::ServiceTypeRealization
            ) {
                return Err(Error::Reference {
                    offset: frame.original.offset(),
                    reason: "structure original has the wrong category",
                });
            }
            if !matches!(frame.node.kind, NodeKind::Structure) {
                return Err(Error::Reference {
                    offset: frame.original.offset(),
                    reason: "actual declaration is not a constructed attribute",
                });
            }
            budget.charge(size_of::<Scope<'original>>())?;
            let scope =
                self.presence_scope_with_budget(frame.original, Usage::Normal, rules, budget)?;
            let mut counts = Vec::new();
            for _ in scope.conditions() {
                budget.spend(1)?;
                budget.push(&mut counts, 0usize)?;
            }
            for node in &frame.node.children {
                let mut selected = None;
                for (index, condition) in scope.conditions().iter().enumerate() {
                    let name = condition.member.attribute("name").ok_or(Error::Reference {
                        offset: condition.member.offset(),
                        reason: "constructed original field has no name",
                    })?;
                    budget.spend(
                        1usize
                            .saturating_add(name.len())
                            .saturating_add(node.name.len()),
                    )?;
                    if name == node.name.as_ref() && selected.replace(index).is_some() {
                        return Err(Error::Duplicate {
                            offset: condition.member.offset(),
                        });
                    }
                }
                let index = selected.ok_or(Error::Reference {
                    offset: frame.original.offset(),
                    reason: "actual structure field has no original declaration",
                })?;
                counts[index] = counts[index].checked_add(1).ok_or(Error::Capacity {
                    resource: "constructed field cardinality",
                    limit: limits.max_work,
                })?;
                let member = scope.conditions()[index].member;
                let mut category = member.attribute("typeKind").unwrap_or("BASIC");
                let mut expected = member.attribute("type");
                let fc = member.attribute("fc");
                budget.spend(
                    1usize
                        .saturating_add(category.len())
                        .saturating_add(expected.map_or(0, str::len))
                        .saturating_add(fc.map_or(0, str::len)),
                )?;
                let functional_constraint_agreement = match (fc, node.functional_constraint) {
                    (Some(expected), Some(actual)) => expected
                        .parse::<FunctionalConstraint>()
                        .ok()
                        .map(|expected| expected == actual),
                    (None, Some(actual)) => frame
                        .node
                        .functional_constraint
                        .map(|expected| expected == actual),
                    (None, None) => None,
                    _ => Some(false),
                };
                let target = self.field_type_with_budget(
                    member,
                    frame.parameter.map(|parameter| (frame.original, parameter)),
                    budget,
                )?;
                if matches!(category, "undefined" | "SCSM") {
                    match target.map(|target| target.kind()) {
                        Some(Kind::BasicType) => {
                            category = "BASIC";
                            expected = target.and_then(|target| target.attribute("name"));
                        }
                        Some(Kind::Enumeration) => category = "ENUMERATED",
                        Some(
                            Kind::ConstructedAttribute
                            | Kind::ServiceConstructedAttribute
                            | Kind::ServiceTypeRealization,
                        ) => category = "CONSTRUCTED",
                        _ => {}
                    }
                }
                let type_agreement = match (category, expected, target, &node.kind) {
                    ("BASIC", Some(expected), _, NodeKind::Value(ValueType::Declared(actual))) => {
                        expected
                            .parse::<BasicType>()
                            .ok()
                            .map(|expected| expected == *actual)
                    }
                    ("CONSTRUCTED", _, Some(target), NodeKind::Structure) => {
                        budget.push(
                            &mut frames,
                            Frame {
                                original: target,
                                node,
                                depth: frame.depth + 1,
                                parameter: Some(member),
                            },
                        )?;
                        Some(true)
                    }
                    ("ENUMERATED", _, Some(target), NodeKind::Enumeration { .. }) => {
                        budget.charge(size_of::<Enumeration<'declaration, 'original>>())?;
                        let result = self.assess_enumeration_with_budget(target, node, budget)?;
                        let matched = match result.relationship {
                            EnumerationRelationship::Equivalent
                            | EnumerationRelationship::CompatibleSubset => Some(true),
                            EnumerationRelationship::Conflict => Some(false),
                            EnumerationRelationship::OriginalAmbiguity => None,
                        };
                        unresolved |=
                            result.relationship == EnumerationRelationship::OriginalAmbiguity;
                        budget.push(&mut enumerations, result)?;
                        matched
                    }
                    ("BASIC" | "CONSTRUCTED" | "ENUMERATED", Some(_), Some(_), _) => Some(false),
                    _ => None,
                };
                budget.spend(1 + node.array_dimensions.len())?;
                let array_agreement = matches!(member.attribute("isArray"), Some("true" | "1"))
                    != node.array_dimensions.is_empty();
                conflict |= type_agreement == Some(false)
                    || functional_constraint_agreement == Some(false)
                    || !array_agreement;
                unresolved |= type_agreement.is_none()
                    || functional_constraint_agreement.is_none()
                    || node
                        .array_dimensions
                        .iter()
                        .any(|axis| axis.count.is_none());
                budget.push(
                    &mut fields,
                    Field {
                        node,
                        original: member,
                        resolved_type: target,
                        depth: frame.depth,
                        type_agreement,
                        functional_constraint_agreement,
                        array_agreement,
                    },
                )?;
            }
            let mut observations = Vec::new();
            for (index, condition) in scope.conditions().iter().enumerate() {
                budget.spend(1)?;
                budget.push(
                    &mut observations,
                    Observation {
                        member: condition.member,
                        instances: Instances::Single(counts[index]),
                        evidence: Evidence::Unknown,
                    },
                )?;
            }
            let assessment = scope.validate_observations(&observations, budget)?;
            conflict |= matches!(assessment, Assessment::Violated { .. });
            unresolved |= matches!(assessment, Assessment::Indeterminate);
            budget.push(&mut presence, assessment)?;
        }
        (budget.checkpoint)()?;
        Ok(Declaration {
            fields,
            presence,
            enumerations,
            conflict,
            unresolved,
            reserved_bytes: budget.bytes,
        })
    }
}
