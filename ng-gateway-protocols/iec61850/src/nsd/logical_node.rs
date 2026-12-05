//! Complete LN declarations join namespace, original membership and full CDC trees in one operation.

use super::{
    presence::{Assessment, RuleSet, Scope, Usage},
    set::{Limits, NamespaceSet},
    Definition, Error,
};
use crate::{
    engineering::{
        namespace::{
            coverage::{Coverage, Position},
            Declarations as NamespaceDeclarations,
        },
        DataNode, LogicalDevice, LogicalNode,
    },
    nsd::{
        cdc::Declaration as CdcDeclaration,
        instance::{Context as InstanceContext, Declaration as InstanceDeclaration},
        namespace::{Declarations, Rules, State},
        profile::{Context, ControlModelEvidence, SubstitutionEvidence},
        set::Budget,
    },
};
use std::{
    mem::{self, size_of},
    ptr, slice,
};

/// Every actual top-level DO retains its exact namespace and complete original type tree.
pub struct Object<'declaration, 'original> {
    /// Original namespace values, inheritance and selected type owners.
    pub namespaces: Declarations<'declaration, 'original>,
    /// Full CDC/SDO/constructed/enum result when an exact original CDC is established.
    pub data: Option<CdcDeclaration<'declaration, 'original>>,
    /// Every compact template and concrete override remains independently traceable.
    pub scopes: Vec<NamespaceScope<'declaration, 'original>>,
    /// Known namespace-owner/member/CDC/type/presence conflicts for this actual object.
    pub conflict: bool,
    /// Unqualified namespace/class/CDC/type/context evidence for this actual object.
    pub unresolved: bool,
}

/// One complete source scope binds its own namespace values and original CDC owner.
pub struct NamespaceScope<'declaration, 'original> {
    /// Full actual object hierarchy and independent compact array axes.
    pub path: Box<[&'declaration DataNode]>,
    /// Original template applicability or concrete DAI indices.
    pub position: Position<'declaration>,
    /// Independently bound LD/LN/DATA/CDC original owners.
    pub namespaces: Declarations<'declaration, 'original>,
    /// Complete original declaration values, including unselected setting-group identities.
    pub declarations: NamespaceDeclarations<'declaration>,
    /// Presence is assessed for this exact namespace instance, independently of its template.
    pub presence: Option<Assessment<'original>>,
    /// Exact documentary substitution statement and independent captured SV witness.
    pub substitution: SubstitutionEvidence,
    /// Declared control model and separate actual CF read evidence for this exact scope.
    pub control_model: ControlModelEvidence,
    /// Retained exact original locator of the scoped PICS assertion.
    pub substitution_locator: Option<Box<str>>,
    /// Established original CDC ownership or complete field/presence conflicts.
    pub conflict: bool,
    /// Namespace, bounds, type or contextual authority remains unproven.
    pub unresolved: bool,
}

/// Joined declaration evidence remains separate from actual MMS/profile/native runtime authority.
pub struct Declaration<'declaration, 'original> {
    /// Original LN selected by every actual object's independently resolved LN namespace.
    pub original: Option<Definition<'original>>,
    /// Full actual object/member correspondence, including original mandatory/group obligations.
    pub membership: Option<InstanceDeclaration<'declaration, 'original>>,
    /// Every actual top-level object in original SCL order, never a caller subset.
    pub objects: Vec<Object<'declaration, 'original>>,
    /// At least one known namespace-owner/member/CDC/type/presence fact conflicts.
    pub conflict: bool,
    /// Missing original values/types/context must be qualified before runtime admission.
    pub unresolved: bool,
    /// Complete originals, all stage scratch and retained response reservation.
    pub reserved_bytes: usize,
}

/// A whole actual logical-device declaration owns all joined LN results under one allowance.
pub struct Device<'declaration, 'original> {
    /// Complete work consumed by all joined node stages, separate from graph construction.
    pub work_used: usize,
    /// Every actual LN in original declaration order, including full object/type evidence.
    pub logical_nodes: Vec<Declaration<'declaration, 'original>>,
    /// Complete cumulative source/scratch/output reservation for all LNs.
    pub reserved_bytes: usize,
}

/// Explicit rule/profile basis for a complete device declaration operation.
pub struct DeviceContext<'model, 'query> {
    /// Independently selected namespace hierarchy rule book.
    pub namespace_rules: Rules,
    /// Independently selected original presence rule book.
    pub presence_rules: RuleSet,
    /// Complete actual evidence and cited documentary input, or explicit absence.
    pub profile: Option<Context<'model, 'query>>,
}

impl<'original> NamespaceSet<'original> {
    /// Compile all actual device LNs together; namespace input sets cannot omit a whole LN.
    pub fn assess_logical_device<'declaration>(
        &self,
        device: &'declaration LogicalDevice,
        namespaces: &[Vec<Coverage<'declaration>>],
        context: DeviceContext<'declaration, '_>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Device<'declaration, 'original>, Error> {
        let DeviceContext {
            namespace_rules,
            presence_rules,
            profile: context,
        } = context;
        let mut budget = self.assessment_budget(limits, checkpoint)?;
        budget.charge(
            size_of::<Device<'declaration, 'original>>()
                .saturating_add(mem::size_of_val(namespaces)),
        )?;
        if namespaces.len() != device.logical_nodes.len() {
            return Err(Error::Reference {
                offset: 0,
                reason: "device namespace input omits or adds actual LNs",
            });
        }
        if let Some(context) = context {
            context.validate(device, &mut budget)?;
        }
        let mut logical_nodes = Vec::new();
        for (node, namespaces) in device.logical_nodes.iter().zip(namespaces) {
            budget.spend(1)?;
            budget.charge(
                size_of::<Declaration<'declaration, 'original>>()
                    .saturating_add(mem::size_of_val(namespaces.as_slice())),
            )?;
            if namespaces
                .iter()
                .any(|value| !ptr::eq(value.root().device, device))
            {
                return Err(Error::Reference {
                    offset: 0,
                    reason: "namespace input belongs to another actual device",
                });
            }
            let result = self.assess_logical_node_with_budget(
                node,
                namespaces,
                namespace_rules,
                presence_rules,
                context,
                &mut budget,
            )?;
            budget.push(&mut logical_nodes, result)?;
        }
        (budget.checkpoint)()?;
        Ok(Device {
            work_used: budget.work,
            logical_nodes,
            reserved_bytes: budget.bytes,
        })
    }

    /// Compile complete actual LN declarations through the canonical namespace and type graph.
    /// Namespace input rows must cover every actual object by exact original pointer and order.
    pub fn assess_logical_node<'declaration>(
        &self,
        logical_node: &'declaration LogicalNode,
        namespaces: &[Coverage<'declaration>],
        namespace_rules: Rules,
        presence_rules: RuleSet,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Declaration<'declaration, 'original>, Error> {
        let mut budget = self.assessment_budget(limits, checkpoint)?;
        budget.charge(
            size_of::<Declaration<'declaration, 'original>>()
                .saturating_add(mem::size_of_val(namespaces)),
        )?;
        self.assess_logical_node_with_budget(
            logical_node,
            namespaces,
            namespace_rules,
            presence_rules,
            None,
            &mut budget,
        )
    }

    /// A domain compile retains cumulative authority across every complete logical-node declaration.
    pub(super) fn assess_logical_node_with_budget<'declaration>(
        &self,
        logical_node: &'declaration LogicalNode,
        namespaces: &[Coverage<'declaration>],
        namespace_rules: Rules,
        presence_rules: RuleSet,
        context: Option<Context<'declaration, '_>>,
        budget: &mut Budget<'_>,
    ) -> Result<Declaration<'declaration, 'original>, Error> {
        if namespaces.len() != logical_node.objects.len() {
            return Err(Error::Reference {
                offset: 0,
                reason: "LN namespace inputs omit or add actual objects",
            });
        }
        let mut bindings = Vec::new();
        let mut original: Option<Definition<'original>> = None;
        let mut conflict = false;
        let mut unresolved = logical_node.declared_class.is_none() || namespaces.is_empty();
        // Bind and validate the complete owner set before evaluating any parameterized CDC.
        for (index, coverage) in namespaces.iter().enumerate() {
            let input = coverage.root();
            budget.spend(1)?;
            if !ptr::eq(input.logical_node, logical_node)
                || !ptr::eq(input.object, &logical_node.objects[index])
                || input.object_depth != 1
            {
                return Err(Error::Reference {
                    offset: 0,
                    reason: "LN namespace input belongs to a different actual instance/object",
                });
            }
            let bound =
                self.bind_declaration_namespaces_with_budget(input, namespace_rules, budget)?;
            if let Some(candidate) = bound.logical_node_definition {
                if let Some(previous) = original {
                    conflict |= !ptr::eq(previous.document, candidate.document)
                        || previous.index != candidate.index;
                } else {
                    original = Some(candidate);
                }
            } else {
                unresolved = true;
            }
            budget.push(&mut bindings, bound)?;
        }
        let membership = if let Some(original) = original {
            budget.charge(size_of::<Scope<'original>>())?;
            let scope =
                self.presence_scope_with_budget(original, Usage::Normal, presence_rules, budget)?;
            budget.charge(size_of::<InstanceDeclaration<'declaration, 'original>>())?;
            let result = scope.assess_declaration_with_budget(logical_node, context, budget)?;
            conflict |=
                result.cdc_conflict || matches!(result.presence, Assessment::Violated { .. });
            unresolved |= result.unresolved;
            Some(result)
        } else {
            unresolved = true;
            None
        };
        let mut objects = Vec::new();
        for (index, (coverage, bound)) in namespaces.iter().zip(bindings).enumerate() {
            let input = coverage.root();
            budget.spend(1)?;
            let parameter = membership
                .as_ref()
                .and_then(|membership| membership.members.get(index))
                .map(|member| member.original);
            let mut object_conflict =
                bound
                    .logical_node_definition
                    .zip(original)
                    .is_some_and(|(candidate, expected)| {
                        !ptr::eq(candidate.document, expected.document)
                            || candidate.index != expected.index
                    });
            let mut object_unresolved = [bound.ld, bound.ln, bound.data, bound.cdc]
                .iter()
                .any(|state| matches!(state, State::Unknown { .. }))
                || bound.logical_node_definition.is_none();
            let data = if let Some(cdc) = bound.cdc_definition {
                budget.charge(size_of::<CdcDeclaration<'declaration, 'original>>())?;
                let result = self.assess_cdc_tree_with_budget(
                    cdc,
                    input.object,
                    presence_rules,
                    Some(InstanceContext {
                        logical_node,
                        object: input.object,
                        namespaces: &bound,
                        parameter,
                        profile: context,
                        path: slice::from_ref(&input.object),
                        position: None,
                    }),
                    budget,
                )?;
                budget.spend(result.containers.len().saturating_mul(2))?;
                let type_conflict = result
                    .containers
                    .iter()
                    .any(|container| container.type_conflict);
                let type_unresolved = result
                    .containers
                    .iter()
                    .any(|container| container.type_unresolved);
                conflict |= type_conflict;
                unresolved |= type_unresolved;
                object_conflict |= type_conflict;
                object_unresolved |= type_unresolved;
                Some(result)
            } else {
                unresolved = true;
                object_unresolved = true;
                None
            };
            let mut container_order = Vec::new();
            let containers = data
                .as_ref()
                .map_or(&[][..], |data| data.containers.as_slice());
            budget.reserve(&mut container_order, containers.len())?;
            container_order.extend(0..containers.len());
            budget.spend(
                containers
                    .len()
                    .saturating_mul(2 + (usize::BITS - containers.len().leading_zeros()) as usize),
            )?;
            container_order.sort_unstable_by_key(|index| ptr::from_ref(containers[*index].object));
            let mut scopes = Vec::new();
            budget.reserve(&mut scopes, coverage.entries().len())?;
            for entry in coverage.entries() {
                budget.spend(1 + entry.path.len())?;
                budget.charge(size_of::<Declarations<'declaration, 'original>>())?;
                let namespaces = self.bind_declaration_namespaces_with_budget(
                    &entry.declarations,
                    namespace_rules,
                    budget,
                )?;
                let mut scope_conflict = false;
                let mut presence = None;
                let mut substitution = SubstitutionEvidence::Unknown;
                let mut control_model = ControlModelEvidence::Unknown;
                let mut substitution_locator = None;
                let mut scope_unresolved = [
                    namespaces.ld,
                    namespaces.ln,
                    namespaces.data,
                    namespaces.cdc,
                ]
                .iter()
                .any(|state| matches!(state, State::Unknown { .. }))
                    || namespaces.cdc_definition.is_none()
                    || namespaces.logical_node_definition.is_none();
                let effective = match entry.position {
                    Position::Template {
                        remaining_instances,
                    } => {
                        scope_unresolved |= remaining_instances.is_none();
                        remaining_instances != Some(0)
                    }
                    Position::Instance { bounds_known, .. } => {
                        scope_unresolved |= !bounds_known;
                        true
                    }
                };
                budget.spend(1 + (usize::BITS - container_order.len().leading_zeros()) as usize)?;
                if let Ok(index) = container_order
                    .binary_search_by_key(&ptr::from_ref(entry.declarations.object), |index| {
                        ptr::from_ref(containers[*index].object)
                    })
                {
                    let container = &containers[container_order[index]];
                    let scope = self.presence_scope_with_budget(
                        container.original,
                        Usage::Normal,
                        presence_rules,
                        budget,
                    )?;
                    let contextual = scope.assess_data_object_with_budget(
                        entry.declarations.object,
                        Some(InstanceContext {
                            logical_node,
                            object: entry.declarations.object,
                            namespaces: &namespaces,
                            parameter,
                            profile: context,
                            path: &entry.path,
                            position: Some(entry.position),
                        }),
                        Some(self),
                        budget,
                    )?;
                    scope_conflict |= container.type_conflict
                        || contextual.conflict
                        || contextual.profile_conflict
                        || matches!(contextual.presence, Assessment::Violated { .. });
                    scope_unresolved |= container.type_unresolved
                        || matches!(contextual.presence, Assessment::Indeterminate)
                        || (context.is_some() && contextual.control_model.unresolved());
                    presence = Some(contextual.presence);
                    substitution = contextual.substitution;
                    control_model = contextual.control_model;
                    substitution_locator = contextual.substitution_locator;
                    if let Some(original) = namespaces.cdc_definition {
                        scope_conflict |= !ptr::eq(original.document, container.original.document)
                            || original.index != container.original.index;
                    }
                } else {
                    scope_unresolved = true;
                }
                if effective {
                    object_conflict |= scope_conflict;
                    object_unresolved |= scope_unresolved;
                }
                let mut path = Vec::new();
                budget.reserve(&mut path, entry.path.len())?;
                path.extend_from_slice(&entry.path);
                scopes.push(NamespaceScope {
                    path: path.into_boxed_slice(),
                    position: entry.position,
                    namespaces,
                    declarations: entry.declarations,
                    presence,
                    substitution,
                    control_model,
                    substitution_locator,
                    conflict: scope_conflict,
                    unresolved: scope_unresolved,
                });
            }
            conflict |= object_conflict;
            unresolved |= object_unresolved;
            budget.push(
                &mut objects,
                Object {
                    namespaces: bound,
                    data,
                    scopes,
                    conflict: object_conflict,
                    unresolved: object_unresolved,
                },
            )?;
        }
        if let Some(result) = &membership {
            for (index, member) in result.members.iter().enumerate() {
                budget.spend(1)?;
                if let Some(cdc) = objects[index].namespaces.cdc_definition {
                    budget.spend(
                        member
                            .original
                            .attribute("type")
                            .map_or(0, str::len)
                            .saturating_add(cdc.attribute("name").map_or(0, str::len)),
                    )?;
                    let mismatch = member.original.attribute("type") != cdc.attribute("name");
                    conflict |= mismatch;
                    objects[index].conflict |= mismatch;
                }
                objects[index].conflict |= member.cdc_agreement == Some(false);
            }
        }
        (budget.checkpoint)()?;
        Ok(Declaration {
            original,
            membership,
            objects,
            conflict,
            unresolved,
            reserved_bytes: budget.bytes,
        })
    }
}
