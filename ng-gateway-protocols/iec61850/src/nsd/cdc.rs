//! CDC/SDO, constructed and enum declarations compile together under the canonical namespace graph.

use super::{
    instance::{DataObject, Enumeration, EnumerationRelationship},
    presence::{Assessment, RuleSet, Scope, Usage},
    set::{Limits, NamespaceSet},
    Definition, Error, Kind,
};
use crate::{
    engineering::{BasicType, DataNode, NodeKind, ValueType},
    nsd::{instance::Context, set::Budget, structure::Declaration as StructureDeclaration},
};
use std::mem::size_of;

/// Actual declared object and its expected original CDC before complete field assessment.
struct Frame<'declaration, 'original> {
    original: Definition<'original>,
    object: &'declaration DataNode,
    depth: usize,
    /// Exact LN member or parent SDO supplying this CDC parameter.
    parameter: Option<Definition<'original>>,
}

/// One complete actual CDC container and original field/presence assessment.
pub struct Container<'declaration, 'original> {
    /// Exact original CDC whose import scope owns every child reference.
    pub original: Definition<'original>,
    /// Actual declared DO/SDO, including compact array cardinalities.
    pub object: &'declaration DataNode,
    /// Root is depth one; nested SDO containers remain independently visible.
    pub depth: usize,
    /// Complete actual/original field/presence/FC/primitive/array relationships.
    pub assessment: DataObject<'declaration, 'original>,
    /// Complete primitive/FC/array/constructed/enum conflicts, independently of contextual presence.
    pub type_conflict: bool,
    /// Complete primitive/FC/array/constructed/enum unknowns, independently of contextual presence.
    pub type_unresolved: bool,
}

/// Joined full CDC tree still does not prove namespace/profile/native runtime conformance.
pub struct Declaration<'declaration, 'original> {
    /// Root and every actual SDO container, without dropping mandatory field obligations.
    pub containers: Vec<Container<'declaration, 'original>>,
    /// Complete constructed descendants, including their own enum/presence evidence.
    pub structures: Vec<StructureDeclaration<'declaration, 'original>>,
    /// Direct CDC enum fields retain full/subset/conflict/ambiguity relationships.
    pub enumerations: Vec<Enumeration<'declaration, 'original>>,
    /// A known primitive/FC/array/presence/enum/CDC relationship conflicts.
    pub conflict: bool,
    /// A type parameter, contextual presence, array or original target remains unqualified.
    pub unresolved: bool,
    /// Complete cumulative originals, stack, scratch and retained result envelope.
    pub reserved_bytes: usize,
}

impl<'original> NamespaceSet<'original> {
    /// Compile every actual CDC/SDO and attribute type through one retained original graph.
    /// No stage replenishes work/bytes or converts a local type ID into semantic authority.
    pub fn assess_cdc_tree<'declaration>(
        &self,
        original: Definition<'original>,
        object: &'declaration DataNode,
        rules: RuleSet,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Declaration<'declaration, 'original>, Error> {
        let mut budget = self.assessment_budget(limits, checkpoint)?;
        budget.charge(size_of::<Declaration<'declaration, 'original>>())?;
        self.assess_cdc_tree_with_budget(original, object, rules, None, &mut budget)
    }

    /// All CDC/SDO, structure and enum descendants retain the outer caller's complete envelope.
    pub(super) fn assess_cdc_tree_with_budget<'declaration>(
        &self,
        original: Definition<'original>,
        object: &'declaration DataNode,
        rules: RuleSet,
        context: Option<Context<'_, 'declaration, 'original>>,
        budget: &mut Budget<'_>,
    ) -> Result<Declaration<'declaration, 'original>, Error> {
        let limits = budget.limits;
        let mut frames = Vec::new();
        budget.push(
            &mut frames,
            Frame {
                original,
                object,
                depth: 1,
                parameter: context.and_then(|context| context.parameter),
            },
        )?;
        let mut containers = Vec::new();
        let mut structures = Vec::new();
        let mut enumerations = Vec::new();
        let mut conflict = false;
        let mut unresolved = false;
        while let Some(frame) = frames.pop() {
            budget.spend(1)?;
            if frame.depth > limits.max_depth {
                return Err(Error::Capacity {
                    resource: "CDC declaration tree depth",
                    limit: limits.max_depth,
                });
            }
            if frame.original.kind() != Kind::Cdc {
                return Err(Error::Reference {
                    offset: frame.original.offset(),
                    reason: "CDC tree original has the wrong category",
                });
            }
            budget.charge(size_of::<Scope<'original>>())?;
            let scope =
                self.presence_scope_with_budget(frame.original, Usage::Normal, rules, budget)?;
            budget.charge(size_of::<DataObject<'declaration, 'original>>())?;
            let mut assessment =
                scope.assess_data_object_with_budget(frame.object, context, Some(self), budget)?;
            let mut type_conflict = assessment.conflict;
            let mut open = false;
            for attribute in &mut assessment.attributes {
                budget.spend(1)?;
                let category = attribute.original.attribute("typeKind").unwrap_or("BASIC");
                budget.spend(1 + category.len())?;
                if attribute.original.kind() == Kind::SubDataObject {
                    let target = self.field_type_with_budget(
                        attribute.original,
                        frame.parameter.map(|parameter| (frame.original, parameter)),
                        budget,
                    )?;
                    attribute.resolved_type = target;
                    match (target, &attribute.node.kind) {
                        (Some(target), NodeKind::DataObject { .. }) => budget.push(
                            &mut frames,
                            Frame {
                                original: target,
                                object: attribute.node,
                                depth: frame.depth + 1,
                                parameter: Some(attribute.original),
                            },
                        )?,
                        (Some(_), _) => {
                            attribute.type_agreement = Some(false);
                            conflict = true;
                        }
                        (None, _) => {
                            attribute.type_agreement = None;
                            open = true;
                        }
                    }
                } else if matches!(
                    category,
                    "CONSTRUCTED" | "ENUMERATED" | "SCSM" | "undefined"
                ) {
                    let target = self.field_type_with_budget(
                        attribute.original,
                        frame.parameter.map(|parameter| (frame.original, parameter)),
                        budget,
                    )?;
                    attribute.resolved_type = target;
                    let category = if matches!(category, "undefined" | "SCSM") {
                        match target.map(|target| target.kind()) {
                            Some(Kind::BasicType) => "BASIC",
                            Some(Kind::Enumeration) => "ENUMERATED",
                            Some(
                                Kind::ConstructedAttribute
                                | Kind::ServiceConstructedAttribute
                                | Kind::ServiceTypeRealization,
                            ) => "CONSTRUCTED",
                            _ => "undefined",
                        }
                    } else {
                        category
                    };
                    match (category, target, &attribute.node.kind) {
                        ("BASIC", Some(target), NodeKind::Value(ValueType::Declared(actual)))
                            if target.kind() == Kind::BasicType =>
                        {
                            attribute.type_agreement = target
                                .attribute("name")
                                .and_then(|name| name.parse::<BasicType>().ok())
                                .map(|expected| expected == *actual);
                        }
                        ("BASIC", Some(target), _) if target.kind() == Kind::BasicType => {
                            attribute.type_agreement = Some(false);
                        }
                        ("CONSTRUCTED", Some(target), NodeKind::Structure) => {
                            budget.charge(size_of::<
                                StructureDeclaration<'declaration, 'original>,
                            >())?;
                            let result = self.assess_structure_with_budget(
                                target,
                                attribute.node,
                                rules,
                                frame.depth + 1,
                                Some(attribute.original),
                                budget,
                            )?;
                            type_conflict |= result.conflict;
                            open |= result.unresolved;
                            attribute.type_agreement = if result.unresolved {
                                None
                            } else {
                                Some(!result.conflict)
                            };
                            budget.push(&mut structures, result)?;
                        }
                        ("ENUMERATED", Some(target), NodeKind::Enumeration { .. }) => {
                            budget.charge(size_of::<Enumeration<'declaration, 'original>>())?;
                            let result = self.assess_enumeration_with_budget(
                                target,
                                attribute.node,
                                budget,
                            )?;
                            attribute.type_agreement = match result.relationship {
                                EnumerationRelationship::Equivalent
                                | EnumerationRelationship::CompatibleSubset => Some(true),
                                EnumerationRelationship::Conflict => Some(false),
                                EnumerationRelationship::OriginalAmbiguity => None,
                            };
                            type_conflict |= attribute.type_agreement == Some(false);
                            open |= attribute.type_agreement.is_none();
                            budget.push(&mut enumerations, result)?;
                        }
                        ("SCSM", _, _) | (_, None, _) => {
                            attribute.type_agreement = None;
                            open = true;
                        }
                        _ => {
                            attribute.type_agreement = Some(false);
                            conflict = true;
                        }
                    }
                }
                open |= attribute.type_agreement.is_none()
                    || attribute.functional_constraint_agreement.is_none()
                    || attribute
                        .node
                        .array_dimensions
                        .iter()
                        .any(|axis| axis.count.is_none());
            }
            budget.spend(1 + assessment.attributes.len())?;
            assessment.conflict |= assessment.attributes.iter().any(|attribute| {
                attribute.type_agreement == Some(false)
                    || attribute.functional_constraint_agreement == Some(false)
                    || !attribute.array_agreement
            });
            type_conflict |= assessment.conflict;
            assessment.unresolved =
                open || matches!(assessment.presence, Assessment::Indeterminate);
            conflict |= type_conflict
                || assessment.profile_conflict
                || matches!(assessment.presence, Assessment::Violated { .. });
            unresolved |= open || matches!(assessment.presence, Assessment::Indeterminate);
            budget.push(
                &mut containers,
                Container {
                    original: frame.original,
                    object: frame.object,
                    depth: frame.depth,
                    assessment,
                    type_conflict,
                    type_unresolved: open,
                },
            )?;
        }
        (budget.checkpoint)()?;
        Ok(Declaration {
            containers,
            structures,
            enumerations,
            conflict,
            unresolved,
            reserved_bytes: budget.bytes,
        })
    }
}
