//! Whole-device declaration/original/actual namespace closure under one explicit rule basis.

use super::{
    logical_node::Device,
    namespace::{
        effective::{State as Effective, Value},
        observed::Comparison,
        Rules, State,
    },
    presence::RuleSet,
    set::{Budget, Limits, NamespaceSet},
    ComponentIdentity, Error,
};
use crate::{
    engineering::{
        comparison::Status,
        mapping::Rules as MappingRules,
        namespace::{
            coverage::{Limits as CoverageLimits, Position, Selection},
            observation::Evidence,
            Limits as ObservationLimits, Selection as ObservationSelection,
        },
        type_qualification::Assessment as TypeAssessment,
        PathComponent, Server,
    },
    error::ProtocolError,
    mms::model::Limits as ModelLimits,
    nsd::{
        logical_node::DeviceContext,
        namespace::{effective::Context as EffectiveContext, observed::Assessment},
        profile::{Context, Substitution},
        Document,
    },
};
use std::{mem::size_of, ptr};

/// Operation errors preserve protocol extraction and original NSD failure boundaries.
#[derive(Debug, thiserror::Error)]
pub enum QualificationError {
    /// Exact namespace/original closure, work, byte or cancellation failure.
    #[error(transparent)]
    Namespace(#[from] Error),
    /// Complete source-model extraction failed before any qualification is granted.
    #[error(transparent)]
    Model(#[from] ProtocolError),
}

/// One actually assessed compact scope; no array elements or absent read values are invented.
pub struct Scope<'model, 'original> {
    /// Complete declaration indices retained by this assessment's own declaration result.
    pub logical_node: usize,
    /// Exact top-level object index in the declared LN.
    pub object: usize,
    /// Exact compact template/concrete scope index, independent of flattened point projections.
    pub scope: usize,
    /// A known actual/original/type/lexical namespace fact conflicts.
    pub conflict: bool,
    /// Actual namespace, profile, concrete array or contextual authority remains missing.
    pub unresolved: bool,
    /// Complete independent actual type/read/selection/native-value witnesses.
    pub actual: Evidence<'model>,
    /// Exact observed namespace pin and lexical relationship, independent of inheritance.
    pub binding: Assessment<'original>,
    /// Actual effective LD original owner.
    pub ld: Effective<'original>,
    /// Actual effective LN original owner.
    pub ln: Effective<'original>,
    /// Actual effective DATA original owner.
    pub data: Effective<'original>,
    /// Actual effective CDC original owner, separate from DATA inheritance.
    pub cdc: Effective<'original>,
}

/// Namespace evidence is immutable and grants no edition, physical, security or publication authority.
pub struct Qualification<'model, 'original> {
    /// Exact immutable original owners prevent joining a proof with another namespace set.
    originals: Vec<&'original Document>,
    declaration: Device<'model, 'original>,
    types: TypeAssessment<'model>,
    observations: Vec<Scope<'model, 'original>>,
    conflict: bool,
    unresolved: bool,
    /// Complete work used beyond the set's separately accounted construction.
    pub work_used: usize,
    /// Complete set, coverage, scratch, declaration and observation allocation envelope.
    pub reserved_bytes: usize,
}

/// Complete model pair and independently established rule inputs, without a caller-supplied LN subset.
pub struct DeviceInput<'model, 'query> {
    /// Complete immutable declared server.
    pub declaration: &'model Server,
    /// Complete same-generation actual observed server.
    pub observation: &'model Server,
    /// Exact selected logical-device name.
    pub domain: &'query str,
    /// Explicit applicable namespace rule book.
    pub rules: Rules,
    /// Capture-time applicability for actual hierarchy interpretation; absence never defaults.
    pub actual_rules: Option<Rules>,
    /// Independent original presence-rule interpretation.
    pub presence_rules: RuleSet,
    /// Exact documentary substitution declarations verified by the host source owner.
    pub substitution: &'query [Substitution<'query>],
    /// Explicit per-part SCSM applicability for this selected captured domain.
    pub mapping: Option<MappingRules>,
}

impl<'model, 'original> Qualification<'model, 'original> {
    /// Compare actual original arena pointers, not namespace-coordinate equality.
    pub(super) fn belongs_to(&self, set: &NamespaceSet<'_>) -> bool {
        set.has_originals(&self.originals)
    }

    /// Complete borrowed arena count bounds later ownership checks.
    pub(super) fn original_count(&self) -> usize {
        self.originals.len()
    }
    /// Borrow the complete assessed declaration; callers cannot mutate qualification facts.
    pub fn declaration(&self) -> &Device<'model, 'original> {
        &self.declaration
    }
    /// Every effective compact scope remains visible, including precise unknowns/conflicts.
    pub fn observations(&self) -> &[Scope<'model, 'original>] {
        &self.observations
    }
    /// Complete actual FC types are assessed beyond every selected data-set member.
    pub fn types(&self) -> &TypeAssessment<'model> {
        &self.types
    }
    /// Both declared/original and actual effective namespace relationships must be established.
    pub fn complete(&self) -> bool {
        !self.conflict && !self.unresolved
    }
    /// Known conflicts are independent of missing evidence.
    pub fn conflict(&self) -> bool {
        self.conflict
    }
    /// Missing evidence never becomes a default, a caller assertion or a qualification token.
    pub fn unresolved(&self) -> bool {
        self.unresolved
    }
}

impl<'original> NamespaceSet<'original> {
    /// Join every actual LN/object/compact scope; callers cannot omit an inconvenient namespace row.
    /// Rule applicability must be established separately from capture-time declarations.
    pub fn qualify_logical_device<'model, 'query: 'model>(
        &self,
        input: DeviceInput<'model, 'query>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Qualification<'model, 'original>, QualificationError> {
        let DeviceInput {
            declaration,
            observation,
            domain,
            rules,
            actual_rules,
            presence_rules,
            substitution,
            mapping,
        } = input;
        let mut budget = self.assessment_budget(limits, checkpoint)?;
        budget.charge(size_of::<Qualification<'model, 'original>>())?;
        budget.spend(1 + domain.len())?;
        let device = declaration
            .device(domain)
            .ok_or(ProtocolError::InvalidValue(
                "qualified declaration domain is absent",
            ))?;
        if let Some(actual) = observation.device(domain) {
            Context {
                mapping,
                declaration_server: declaration,
                observation_server: observation,
                observation: actual,
                substitution,
            }
            .validate(device, &mut budget)?;
        }
        let mut termination = None;
        let types = TypeAssessment::compile(
            device,
            observation,
            mapping,
            ModelLimits {
                max_depth: limits.max_depth,
                max_bytes: remaining_bytes(&budget)?,
                max_array_elements: u32::MAX,
            },
            remaining_work(&budget)?,
            &mut || {
                (budget.checkpoint)().map_err(|error| {
                    termination = Some(error);
                    ProtocolError::Cancelled
                })
            },
        )
        .map_err(|error| {
            termination.map_or(
                QualificationError::Model(error),
                QualificationError::Namespace,
            )
        })?;
        budget.spend(types.work_used)?;
        budget.charge(types.reserved_bytes)?;
        let mut inputs = Vec::new();
        for node in &device.logical_nodes {
            budget.spend(1)?;
            let mut values = Vec::new();
            for object in &node.objects {
                let mut additional = Vec::new();
                for claim in substitution {
                    for scope in &claim.objects {
                        budget.spend(1 + scope.logical_node.len() + scope.path.len())?;
                        if scope.logical_node == node.name.as_ref()
                            && scope
                                .path
                                .first()
                                .is_some_and(|part| part.name.as_ref() == object.name.as_ref())
                            && scope.path.iter().any(|part| !part.indices.is_empty())
                        {
                            budget.push(&mut additional, scope.path.as_ref())?;
                        }
                    }
                }
                let mut termination = None;
                let coverage = declaration
                    .namespace_coverage(
                        Selection {
                            domain,
                            logical_node: &node.name,
                            object: &object.name,
                        },
                        &additional,
                        CoverageLimits {
                            max_work: remaining_work(&budget)?,
                            max_bytes: remaining_bytes(&budget)?,
                            max_depth: limits.max_depth,
                        },
                        &mut || {
                            (budget.checkpoint)().map_err(|error| {
                                termination = Some(error);
                                ProtocolError::Cancelled
                            })
                        },
                    )
                    .map_err(|error| {
                        termination.map_or(
                            QualificationError::Model(error),
                            QualificationError::Namespace,
                        )
                    })?;
                budget.spend(coverage.work_used)?;
                budget.charge(coverage.reserved_bytes)?;
                budget.push(&mut values, coverage)?;
            }
            budget.push(&mut inputs, values)?;
        }
        let result = self.assess_logical_device(
            device,
            &inputs,
            DeviceContext {
                namespace_rules: rules,
                presence_rules,
                profile: observation.device(domain).map(|actual| Context {
                    mapping,
                    declaration_server: declaration,
                    observation_server: observation,
                    observation: actual,
                    substitution,
                }),
            },
            Limits {
                max_work: remaining_work(&budget)?,
                max_bytes: remaining_bytes(&budget)?
                    .checked_add(self.reserved_bytes())
                    .ok_or(Error::Capacity {
                        resource: "qualification declaration bytes",
                        limit: limits.max_bytes,
                    })?,
                ..limits
            },
            budget.checkpoint,
        )?;
        budget.spend(result.work_used)?;
        budget.charge(
            result
                .reserved_bytes
                .checked_sub(self.reserved_bytes())
                .ok_or(Error::Capacity {
                    resource: "qualification original accounting",
                    limit: limits.max_bytes,
                })?,
        )?;
        budget.spend(types.scopes.len().saturating_mul(2))?;
        let mut conflict = result.logical_nodes.iter().any(|node| node.conflict)
            || types
                .scopes
                .iter()
                .any(|scope| scope.relationship.status == Status::Conflict);
        let mut unresolved = actual_rules.is_none()
            || result.logical_nodes.iter().any(|node| node.unresolved)
            || result.logical_nodes.is_empty()
            || types.scopes.is_empty()
            || types.scopes.iter().any(|scope| {
                matches!(
                    scope.relationship.status,
                    Status::Unknown | Status::DeclaredOnly | Status::ObservedOnly
                )
            });
        let mut observations = Vec::new();
        for (ln_index, (node, assessed)) in device
            .logical_nodes
            .iter()
            .zip(&result.logical_nodes)
            .enumerate()
        {
            for (object_index, object) in assessed.objects.iter().enumerate() {
                for (scope_index, scope) in object.scopes.iter().enumerate() {
                    budget.spend(1)?;
                    if matches!(
                        scope.position,
                        Position::Template {
                            remaining_instances: Some(0)
                        }
                    ) {
                        continue;
                    }
                    let mut path = Vec::new();
                    let selected = match scope.position {
                        Position::Instance { path, .. } => path,
                        Position::Template { .. } => {
                            budget.reserve(&mut path, scope.path.len())?;
                            for value in &scope.path {
                                budget.charge(value.name.len())?;
                                path.push(PathComponent {
                                    name: value.name.clone(),
                                    indices: Vec::new(),
                                });
                            }
                            &path
                        }
                    };
                    let mut termination = None;
                    let actual = observation
                        .namespace_observations(
                            ObservationSelection {
                                domain,
                                logical_node: &node.name,
                                object: selected,
                            },
                            ObservationLimits {
                                max_work: remaining_work(&budget)?,
                                max_depth: limits.max_depth,
                            },
                            &mut || {
                                (budget.checkpoint)().map_err(|error| {
                                    termination = Some(error);
                                    ProtocolError::Cancelled
                                })
                            },
                        )
                        .map_err(|error| {
                            termination.map_or(
                                QualificationError::Model(error),
                                QualificationError::Namespace,
                            )
                        })?;
                    budget.spend(actual.work_used)?;
                    let bound = self.bind_observed_namespaces(
                        &scope.declarations,
                        &actual,
                        stage_limits(self, &budget)?,
                        budget.checkpoint,
                    )?;
                    budget.spend(bound.work_used)?;
                    budget.charge(bound.reserved_bytes)?;
                    let effective = self.effective_observed_namespaces(
                        &bound,
                        &actual,
                        EffectiveContext {
                            rules: actual_rules,
                            declaration: &scope.declarations,
                        },
                        stage_limits(self, &budget)?,
                        budget.checkpoint,
                    )?;
                    budget.spend(effective.work_used)?;
                    budget.charge(effective.reserved_bytes)?;
                    let mut row_conflict = scope.conflict;
                    let mut row_unresolved = scope.unresolved;
                    for (expected, observed, lexical) in [
                        (scope.namespaces.ld, effective.ld, bound.ld.comparison),
                        (scope.namespaces.ln, effective.ln, bound.ln.comparison),
                        (scope.namespaces.data, effective.data, bound.data.comparison),
                        (scope.namespaces.cdc, effective.cdc, bound.cdc.comparison),
                    ] {
                        budget.spend(1)?;
                        row_conflict |= matches!(lexical, Comparison::Conflict)
                            | matches!(observed, Effective::Conflict(_));
                        match (expected_owner(expected), observed) {
                            (Some(owner), Effective::Known(Value { component, .. })) => {
                                row_conflict |= !ptr::eq(owner, component)
                            }
                            _ => row_unresolved = true,
                        }
                    }
                    conflict |= row_conflict;
                    unresolved |= row_unresolved;
                    budget.push(
                        &mut observations,
                        Scope {
                            logical_node: ln_index,
                            object: object_index,
                            scope: scope_index,
                            conflict: row_conflict,
                            unresolved: row_unresolved,
                            actual,
                            binding: bound,
                            ld: effective.ld,
                            ln: effective.ln,
                            data: effective.data,
                            cdc: effective.cdc,
                        },
                    )?;
                }
            }
        }
        let originals = self.retain_originals(&mut budget)?;
        (budget.checkpoint)()?;
        Ok(Qualification {
            originals,
            declaration: result,
            types,
            observations,
            conflict,
            unresolved,
            work_used: budget.work,
            reserved_bytes: budget.bytes,
        })
    }
}

fn expected_owner<'original>(state: State<'_, 'original>) -> Option<&'original ComponentIdentity> {
    match state {
        State::Matched { component, .. } => Some(component),
        State::Definition(value) => value.identity().component(),
        State::Unknown { .. } => None,
    }
}
fn remaining_work(budget: &Budget<'_>) -> Result<usize, Error> {
    budget
        .limits
        .max_work
        .checked_sub(budget.work)
        .filter(|value| *value > 0)
        .ok_or(Error::Capacity {
            resource: "qualification remaining work",
            limit: budget.limits.max_work,
        })
}
fn remaining_bytes(budget: &Budget<'_>) -> Result<usize, Error> {
    budget
        .limits
        .max_bytes
        .checked_sub(budget.bytes)
        .filter(|value| *value > 0)
        .ok_or(Error::Capacity {
            resource: "qualification remaining bytes",
            limit: budget.limits.max_bytes,
        })
}
fn stage_limits(set: &NamespaceSet<'_>, budget: &Budget<'_>) -> Result<Limits, Error> {
    Ok(Limits {
        max_work: remaining_work(budget)?,
        max_bytes: remaining_bytes(budget)?
            .checked_add(set.reserved_bytes())
            .ok_or(Error::Capacity {
                resource: "qualification stage bytes",
                limit: budget.limits.max_bytes,
            })?,
        ..budget.limits
    })
}
