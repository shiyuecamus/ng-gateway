//! Complete declared LN objects map to original members without first-prefix or override authority.

use super::{
    presence::{Assessment, Evidence, Fact, Instances, Observation, Rule, Scope},
    profile::{ControlModel, ControlModelEvidence, ControlModelObservation, SubstitutionEvidence},
    set::{Limits, NamespaceSet},
    Definition, Error, Kind,
};
use crate::{
    engineering::{
        BasicType, DataNode, EnumValue, FunctionalConstraint, LogicalNode, MmsScalar, NodeKind,
        ValueType,
    },
    mms::data::{AccessResult, Data},
};
use std::mem::size_of;

/// Exact declaration context is supplied only by the complete LN compiler.
#[derive(Clone, Copy)]
pub(super) struct Context<'context, 'declaration, 'original> {
    /// Exact LN whose complete Coverage input passed original-pointer validation.
    pub logical_node: &'declaration LogicalNode,
    /// Only this object may use the scope-bound namespace components below.
    pub object: &'declaration DataNode,
    /// All four exact scope-bound owners; unknown states remain explicit in the binding.
    pub namespaces: &'context super::namespace::Declarations<'declaration, 'original>,
    /// Exact member original from complete LN matching; local SCL type IDs supply no parameter.
    pub parameter: Option<Definition<'original>>,
    /// Complete actual evidence and exact documentary claims; no default predicate exists.
    pub profile: Option<super::profile::Context<'declaration, 'context>>,
    /// Complete exact DO/SDO owner path for this effective scope.
    pub path: &'context [&'declaration DataNode],
    /// Exact compact template/concrete selection, absent only on the independent root type pass.
    pub position: Option<crate::engineering::namespace::coverage::Position<'declaration>>,
}

/// One internally matched documentary assertion preserves its exact locator with the derived evidence.
#[derive(Clone, Copy)]
struct AppliedSubstitution<'query> {
    evidence: SubstitutionEvidence,
    locator: Option<&'query str>,
}

impl<'context> Context<'context, '_, '_> {
    /// Borrow exact canonical coverage indices; array templates never select a concrete value.
    fn indices(self, position: usize) -> Option<&'context [u32]> {
        let owner = self.path.get(position)?;
        match self.position {
            Some(crate::engineering::namespace::coverage::Position::Instance {
                path,
                bounds_known: true,
            }) => {
                let selected = path.get(position)?;
                (selected.name == owner.name
                    && selected.indices.len() == owner.array_dimensions.len())
                .then_some(selected.indices.as_slice())
            }
            _ if owner.array_dimensions.is_empty() => Some(&[]),
            _ => None,
        }
    }

    /// Exact captured CF projection order resolves the same scalar object without copied paths.
    fn observed_control_model(
        self,
        budget: &mut super::set::Budget<'_>,
    ) -> Result<ControlModelObservation, Error> {
        let Some(profile) = self.profile else {
            return Ok(ControlModelObservation::Unestablished);
        };
        if profile.mapping != Some(crate::engineering::mapping::Rules::Iec81Edition2) {
            return Ok(ControlModelObservation::Unestablished);
        }
        if profile.observation.observed_directory.is_none() {
            return Ok(ControlModelObservation::Unestablished);
        }
        budget.spend(1 + self.logical_node.name.len() + self.path.len())?;
        let Some(node) = profile.observation.node(&self.logical_node.name) else {
            return Ok(ControlModelObservation::Unestablished);
        };
        let Some(mut actual) = self.path.first().and_then(|part| node.object(&part.name)) else {
            return Ok(ControlModelObservation::Unestablished);
        };
        budget.spend(1 + actual.observed_reads.len() + actual.projections.len())?;
        let Some(read) = actual
            .observed_reads
            .iter()
            .find(|read| read.functional_constraint == FunctionalConstraint::Cf)
        else {
            return Ok(ControlModelObservation::Unestablished);
        };
        let mut value = match &read.result {
            AccessResult::Failure(_) => return Ok(ControlModelObservation::ReadFailure),
            AccessResult::Success(value) => value,
        };
        for position_in_path in 0..self.path.len() {
            let Some(indices) = self.indices(position_in_path) else {
                return Ok(ControlModelObservation::Unestablished);
            };
            budget.spend(1 + indices.len() + actual.array_dimensions.len())?;
            if indices.len() != actual.array_dimensions.len() {
                return Ok(ControlModelObservation::Invalid);
            }
            let Some(declared) = self.path.get(position_in_path) else {
                return Ok(ControlModelObservation::Unestablished);
            };
            budget.spend(declared.array_dimensions.len())?;
            for (declared, observed) in declared
                .array_dimensions
                .iter()
                .zip(&actual.array_dimensions)
            {
                match (declared.count, observed.count) {
                    (Some(left), Some(right)) if left != right => {
                        return Ok(ControlModelObservation::Invalid)
                    }
                    (None, _) | (_, None) => return Ok(ControlModelObservation::Unestablished),
                    _ => {}
                }
            }
            for (index, axis) in indices.iter().zip(&actual.array_dimensions) {
                let Data::Array(values) = value else {
                    return Ok(ControlModelObservation::Invalid);
                };
                if axis.count.is_none_or(|count| *index >= count) {
                    return Ok(ControlModelObservation::Invalid);
                }
                let Some(selected) = usize::try_from(*index)
                    .ok()
                    .and_then(|index| values.get(index))
                else {
                    return Ok(ControlModelObservation::Invalid);
                };
                value = selected;
            }
            let name = self
                .path
                .get(position_in_path + 1)
                .map_or("ctlModel", |part| part.name.as_ref());
            budget.spend(
                1 + name.len()
                    + actual.children.len()
                    + actual.projections.len()
                    + actual.array_dimensions.len(),
            )?;
            let Some(child) = actual.child(name) else {
                return Ok(ControlModelObservation::Unestablished);
            };
            let Some(projection) = actual
                .projections
                .iter()
                .find(|projection| projection.functional_constraint == FunctionalConstraint::Cf)
            else {
                return Ok(ControlModelObservation::Unestablished);
            };
            budget.spend(projection.child_order.len())?;
            let Some(position) = projection
                .child_order
                .iter()
                .position(|index| std::ptr::eq(&actual.children[*index], child))
            else {
                return Ok(ControlModelObservation::Unestablished);
            };
            let Data::Structure(values) = value else {
                return Ok(ControlModelObservation::Invalid);
            };
            let Some(selected) = values.get(position) else {
                return Ok(ControlModelObservation::Invalid);
            };
            actual = child;
            value = selected;
        }
        if !actual.array_dimensions.is_empty()
            || !matches!(
                actual.kind,
                NodeKind::Value(ValueType::Observed(MmsScalar::Signed(4..=128)))
            )
        {
            return Ok(ControlModelObservation::Invalid);
        }
        match value {
            Data::Integer(value) => Ok(u8::try_from(*value)
                .ok()
                .and_then(|value| ControlModel::try_from(value).ok())
                .map_or(
                    ControlModelObservation::Invalid,
                    ControlModelObservation::Value,
                )),
            _ => Ok(ControlModelObservation::Invalid),
        }
    }

    /// Declared control predicates require an exact original enum and one ungrouped value.
    fn control_model(
        self,
        object: &DataNode,
        scope: &Scope<'_>,
        set: &NamespaceSet<'_>,
        budget: &mut super::set::Budget<'_>,
    ) -> Result<Option<ControlModel>, Error> {
        if !std::ptr::eq(object, self.object)
            || (0..self.path.len()).any(|index| self.indices(index).is_none())
        {
            return Ok(None);
        }
        let Some(field) = object.child("ctlModel") else {
            return Ok(None);
        };
        if field.functional_constraint != Some(FunctionalConstraint::Cf)
            || !field.array_dimensions.is_empty()
            || !matches!(field.kind, NodeKind::Enumeration { .. })
        {
            return Ok(None);
        }
        budget.spend(1 + scope.conditions.len())?;
        let Some(member) = scope
            .conditions
            .iter()
            .find(|condition| condition.member.attribute("name") == Some("ctlModel"))
            .map(|condition| condition.member)
        else {
            return Ok(None);
        };
        if member.attribute("fc") != Some("CF")
            || member.attribute("type") != Some("CtlModelKind")
            || member.attribute("typeKind") != Some("ENUMERATED")
        {
            return Ok(None);
        }
        let Some(original) = set.field_type_with_budget(member, None, budget)? else {
            return Ok(None);
        };
        let original_identity = original.document.identity().data();
        if original_identity.is_none_or(|identity| {
            !matches!(
                identity.component.namespace.id.as_ref(),
                "IEC 61850-7-2" | "IEC 61850-7-3"
            ) || identity.component.namespace.version != 2007
        }) {
            return Ok(None);
        }
        let assessment = set.assess_enumeration_with_budget(original, field, budget)?;
        if !matches!(
            assessment.relationship,
            EnumerationRelationship::Equivalent | EnumerationRelationship::CompatibleSubset
        ) {
            return Ok(None);
        }
        let expected = [
            (0, "status-only"),
            (1, "direct-with-normal-security"),
            (2, "sbo-with-normal-security"),
            (3, "direct-with-enhanced-security"),
            (4, "sbo-with-enhanced-security"),
        ];
        let identity = original_identity.ok_or(Error::Reference {
            offset: original.offset(),
            reason: "control-model enum has no original identity",
        })?;
        let Some(lineage) = set.lineage(
            &identity.component.namespace,
            Kind::Enumeration,
            "CtlModelKind",
        )?
        else {
            return Ok(None);
        };
        let mut witnessed = [false; 5];
        for inherited in lineage.members() {
            let member = inherited.declaration;
            budget.spend(1 + member.attribute("name").map_or(0, str::len))?;
            let Some((position, (_, label))) =
                expected.iter().enumerate().find(|(_, (ordinal, _))| {
                    member
                        .attribute("literalVal")
                        .and_then(|value| value.parse::<i32>().ok())
                        == Some(*ordinal)
                })
            else {
                return Ok(None);
            };
            if member.attribute("name") != Some(*label)
                || std::mem::replace(&mut witnessed[position], true)
            {
                return Ok(None);
            }
        }
        if witnessed.into_iter().any(|value| !value) {
            return Ok(None);
        }
        let indices = &self.logical_node.instance_value_indices;
        let path_bytes = self
            .path
            .iter()
            .map(|part| part.name.len() + 1)
            .sum::<usize>()
            + 9;
        budget.spend(
            (2 + (usize::BITS - indices.len().leading_zeros()) as usize).saturating_mul(path_bytes),
        )?;
        let compare = |index: &usize| {
            self.logical_node.instance_values[*index]
                .path
                .iter()
                .map(|part| (part.name.as_ref(), part.indices.as_slice()))
                .cmp(
                    self.path
                        .iter()
                        .enumerate()
                        .map(|(index, part)| {
                            (part.name.as_ref(), self.indices(index).unwrap_or(&[]))
                        })
                        .chain(std::iter::once(("ctlModel", &[][..]))),
                )
        };
        let lower = indices.partition_point(|index| compare(index).is_lt());
        let upper = indices.partition_point(|index| !compare(index).is_gt());
        let values = match upper.saturating_sub(lower) {
            0 => field.default_values.as_slice(),
            1 => self.logical_node.instance_values[indices[lower]]
                .values
                .as_slice(),
            _ => return Ok(None),
        };
        let [value] = values else {
            return Ok(None);
        };
        if value.setting_group.is_some() {
            return Ok(None);
        }
        budget.spend(1 + value.lexical.len())?;
        let NodeKind::Enumeration {
            values: literals, ..
        } = &field.kind
        else {
            return Ok(None);
        };
        let mut ordinal = None;
        for literal in literals {
            budget.spend(1 + literal.label.len())?;
            if value.lexical.as_ref() == literal.label.as_ref()
                && ordinal.replace(literal.ordinal).is_some()
            {
                return Ok(None);
            }
        }
        Ok(ordinal
            .and_then(|ordinal| u8::try_from(ordinal).ok())
            .and_then(|value| ControlModel::try_from(value).ok()))
    }

    /// Documentary support participates only with internally proven complete actual evidence.
    fn substitution(
        self,
        object: &DataNode,
        budget: &mut super::set::Budget<'_>,
    ) -> Result<AppliedSubstitution<'context>, Error> {
        let Some(profile) = self.profile else {
            return Ok(AppliedSubstitution {
                evidence: SubstitutionEvidence::Unknown,
                locator: None,
            });
        };
        if !std::ptr::eq(object, self.object) || profile.observation.observed_directory.is_none() {
            return Ok(AppliedSubstitution {
                evidence: SubstitutionEvidence::Unknown,
                locator: None,
            });
        }
        let mut selected = None;
        for declaration in profile.substitution {
            budget.spend(1 + declaration.locator.len())?;
            if declaration.locator.is_empty() || declaration.locator.len() > 256 {
                return Err(Error::Reference {
                    offset: 0,
                    reason: "substitution declaration has no bounded original locator",
                });
            }
            for candidate in &declaration.objects {
                budget.spend(
                    1 + candidate.domain.len()
                        + candidate.logical_node.len()
                        + candidate.path.len(),
                )?;
                if candidate.domain != profile.observation.domain.as_ref()
                    || candidate.logical_node != self.logical_node.name.as_ref()
                    || candidate.path.len() != self.path.len()
                {
                    continue;
                }
                let mut matches = true;
                for (index, (part, actual)) in candidate.path.iter().zip(self.path).enumerate() {
                    budget.spend(
                        1 + part.name.len() + part.indices.len() + actual.array_dimensions.len(),
                    )?;
                    let indices_match = if part.indices.is_empty() {
                        actual.array_dimensions.is_empty() || self.position.is_some()
                    } else {
                        match self.position {
                            Some(crate::engineering::namespace::coverage::Position::Instance {
                                path,
                                bounds_known: true,
                            }) => path
                                .get(index)
                                .is_some_and(|selected| selected.indices == part.indices),
                            _ => false,
                        }
                    };
                    matches &= part.name == actual.name && indices_match;
                }
                if matches
                    && selected
                        .replace((declaration.support, declaration.source, declaration.locator))
                        .is_some()
                {
                    return Err(Error::Duplicate { offset: 0 });
                }
            }
        }
        let Some((support, source, locator)) = selected else {
            return Ok(AppliedSubstitution {
                evidence: SubstitutionEvidence::Unknown,
                locator: None,
            });
        };
        let Some(node) = profile.observation.node(&self.logical_node.name) else {
            return Ok(AppliedSubstitution {
                evidence: SubstitutionEvidence::Unknown,
                locator: None,
            });
        };
        let Some(mut actual) = self.path.first().and_then(|part| node.object(&part.name)) else {
            return Ok(AppliedSubstitution {
                evidence: SubstitutionEvidence::Unknown,
                locator: None,
            });
        };
        for part in &self.path[1..] {
            budget.spend(1 + part.name.len())?;
            let Some(child) = actual.child(&part.name) else {
                return Ok(AppliedSubstitution {
                    evidence: SubstitutionEvidence::Unknown,
                    locator: None,
                });
            };
            actual = child;
        }
        budget.spend(1 + actual.projections.len())?;
        Ok(AppliedSubstitution {
            evidence: SubstitutionEvidence::Declared {
                support,
                source,
                observed_sv: actual
                    .projections
                    .iter()
                    .any(|projection| projection.functional_constraint == FunctionalConstraint::Sv),
            },
            locator: Some(locator),
        })
    }
    /// A namespace difference requires both exact pinned original owners.
    fn difference(
        left: super::namespace::State<'_, '_>,
        right: super::namespace::State<'_, '_>,
    ) -> Fact {
        match (left, right) {
            (
                super::namespace::State::Matched {
                    component: left, ..
                },
                super::namespace::State::Matched {
                    component: right, ..
                },
            ) => {
                if std::ptr::eq(left, right) {
                    Fact::False
                } else {
                    Fact::True
                }
            }
            _ => Fact::Unknown,
        }
    }
}

/// One actual SCL object and its unchanged original NSD declaration.
pub struct Member<'declaration, 'original> {
    /// Actual declared DO, including compact array dimensions and declared CDC.
    pub object: &'declaration DataNode,
    /// Unique matching original member; competing prefixes/overrides are rejected.
    pub original: Definition<'original>,
    /// Explicit positive name extension, independently of array indices.
    pub number: Option<u32>,
    /// Exact declared CDC agrees with the original expected type; None means unestablished.
    pub cdc_agreement: Option<bool>,
}

/// Full declaration membership and presence remain separate from native/profile conformance.
pub struct Declaration<'declaration, 'original> {
    /// Every actual object, in actual declaration order, retains its original match.
    pub members: Vec<Member<'declaration, 'original>>,
    /// Complete original presence/group assessment, including missing mandatory members.
    pub presence: Assessment<'original>,
    /// At least one actual declared CDC conflicts with its original expected type.
    pub cdc_conflict: bool,
    /// At least one expected/actual CDC or contextual rule still needs qualification.
    pub unresolved: bool,
    /// Cumulative retained originals, construction scratch and result reservation.
    pub reserved_bytes: usize,
}

/// Construction state owns actual instance numbering before borrowed observations are formed.
struct Family {
    count: usize,
    numbers: Vec<u32>,
    numbered: bool,
}

/// One actual CDC field and its original FC/type/array obligations.
pub struct Attribute<'declaration, 'original> {
    /// Actual complete SCL child, not a selected wire projection.
    pub node: &'declaration DataNode,
    /// Actual original NSD DA/SDO/service parameter declaration.
    pub original: Definition<'original>,
    /// Resolved immutable original type, including an exact LN/SDO type parameter.
    pub resolved_type: Option<Definition<'original>>,
    /// Exact functional constraint agreement; None retains unresolved category/context.
    pub functional_constraint_agreement: Option<bool>,
    /// Exact primitive or SDO CDC agreement; constructed/enumerated/open types stay unresolved here.
    pub type_agreement: Option<bool>,
    /// Array declaration agrees independently of its unqualified cardinality/packing.
    pub array_agreement: bool,
}

/// Complete CDC field/presence evidence; runtime, enum and constructed-type closure stay separate.
pub struct DataObject<'declaration, 'original> {
    /// Every actual declared child, retaining original declaration order.
    pub attributes: Vec<Attribute<'declaration, 'original>>,
    /// Complete original CDC presence and group obligations.
    pub presence: Assessment<'original>,
    /// Exact cited substitution statement and independent closed observed SV evidence.
    pub substitution: super::profile::SubstitutionEvidence,
    /// Exact declared ctlModel and independent generation-bound CF read evidence.
    pub control_model: ControlModelEvidence,
    /// A cited support statement conflicts with complete actual object evidence.
    pub profile_conflict: bool,
    /// Exact original locator for the matched documentary support statement.
    pub substitution_locator: Option<Box<str>>,
    /// At least one established type/FC/array fact conflicts with its original declaration.
    pub conflict: bool,
    /// Unestablished context, cardinality or type still needs qualification.
    pub unresolved: bool,
    /// Complete original/scratch/result reservation under one operation envelope.
    pub reserved_bytes: usize,
}

/// Semantic member relationships never compare an SCL-local enum type identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnumerationRelationship {
    /// Every declared value uniquely agrees and covers every original semantic ordinal.
    Equivalent,
    /// Every declared value agrees, but only a subset of original ordinals is declared.
    CompatibleSubset,
    /// A declared value has no agreeing original semantic member.
    Conflict,
    /// Several inherited original declarations compete for an ordinal; no override is inferred.
    OriginalAmbiguity,
}

/// Original candidates for one declared enum value remain inspectable in source order.
pub struct EnumerationMember<'declaration, 'original> {
    /// Actual SCL ordinal and label, independently of its local EnumType ID.
    pub value: &'declaration EnumValue,
    /// All original inherited candidates for this semantic ordinal.
    pub originals: Vec<Definition<'original>>,
    /// Exactly one original ordinal/label agrees; None retains absent/ambiguous evidence.
    pub agreement: Option<bool>,
}

/// Full semantic evidence distinguishes a compatible subset from full list coverage.
pub struct Enumeration<'declaration, 'original> {
    /// Exact admitted original enum selected by its actual reference owner.
    pub original: Definition<'original>,
    /// Unmodified local ID is retained as declaration provenance only.
    pub local_type_id: &'declaration str,
    /// Every declared ordinal/label and its original candidates.
    pub members: Vec<EnumerationMember<'declaration, 'original>>,
    /// Semantic set relationship, not complete device/profile conformance.
    pub relationship: EnumerationRelationship,
    /// Cumulative original, scratch and result reservation.
    pub reserved_bytes: usize,
}

impl<'original> Scope<'original> {
    /// Assess all actual CDC children using the complete original CDC presence scope.
    /// Primitive names are converted by their semantic owner; enum IDs are never compared as types.
    pub fn assess_data_object<'declaration>(
        &self,
        object: &'declaration DataNode,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<DataObject<'declaration, 'original>, Error> {
        let mut budget = self.operation_budget(limits, checkpoint)?;
        budget.charge(size_of::<DataObject<'declaration, 'original>>())?;
        self.assess_data_object_with_budget(object, None, None, &mut budget)
    }

    /// Assess the complete CDC inside a joined operation's cumulative authority envelope.
    pub(super) fn assess_data_object_with_budget<'declaration>(
        &self,
        object: &'declaration DataNode,
        context: Option<Context<'_, 'declaration, 'original>>,
        set: Option<&NamespaceSet<'original>>,
        budget: &mut super::set::Budget<'_>,
    ) -> Result<DataObject<'declaration, 'original>, Error> {
        let limits = budget.limits;
        let NodeKind::DataObject { cdc: Some(cdc), .. } = &object.kind else {
            return Err(Error::Reference {
                offset: self.container.offset(),
                reason: "CDC assessment requires an actual declared CDC identity",
            });
        };
        budget.spend(
            1usize
                .saturating_add(cdc.len())
                .saturating_add(self.container.attribute("name").map_or(0, str::len)),
        )?;
        if self.container.kind() != Kind::Cdc
            || self.container.attribute("name") != Some(cdc.as_ref())
        {
            return Err(Error::Reference {
                offset: self.container.offset(),
                reason: "actual CDC and original scope identity disagree",
            });
        }
        let mut counts = Vec::new();
        for _ in &self.conditions {
            budget.spend(1)?;
            budget.push(&mut counts, 0usize)?;
        }
        let mut attributes = Vec::new();
        let mut conflict = false;
        let mut unresolved = false;
        for node in &object.children {
            let mut selected = None;
            for (index, condition) in self.conditions.iter().enumerate() {
                let name = condition.member.attribute("name").ok_or(Error::Reference {
                    offset: condition.member.offset(),
                    reason: "original CDC field has no name",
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
                offset: self.container.offset(),
                reason: "actual CDC child has no exact original declaration",
            })?;
            counts[index] = counts[index].checked_add(1).ok_or(Error::Capacity {
                resource: "CDC field cardinality",
                limit: limits.max_work,
            })?;
            let original = self.conditions[index].member;
            let fc = original.attribute("fc");
            let expected = original.attribute("type");
            let category = original.attribute("typeKind").unwrap_or("BASIC");
            budget.spend(
                1usize
                    .saturating_add(fc.map_or(0, str::len))
                    .saturating_add(expected.map_or(0, str::len))
                    .saturating_add(category.len()),
            )?;
            let functional_constraint_agreement = match (fc, node.functional_constraint) {
                (Some(expected), Some(actual)) => expected
                    .parse::<FunctionalConstraint>()
                    .ok()
                    .map(|expected| expected == actual),
                (None, None) if original.kind() == Kind::SubDataObject => Some(true),
                _ => None,
            };
            let type_agreement = match (original.kind(), category, expected, &node.kind) {
                (
                    Kind::SubDataObject,
                    _,
                    Some(expected),
                    NodeKind::DataObject {
                        cdc: Some(actual), ..
                    },
                ) => {
                    budget.spend(1 + actual.len())?;
                    Some(expected == actual.as_ref())
                }
                (_, "BASIC", Some(expected), NodeKind::Value(ValueType::Declared(actual))) => {
                    expected
                        .parse::<BasicType>()
                        .ok()
                        .map(|expected| expected == *actual)
                }
                (_, "BASIC", Some(_), NodeKind::Enumeration { .. } | NodeKind::Structure) => {
                    Some(false)
                }
                (_, "ENUMERATED", _, NodeKind::Enumeration { .. })
                | (_, "CONSTRUCTED", _, NodeKind::Structure) => None,
                (_, "ENUMERATED" | "CONSTRUCTED", _, _) => Some(false),
                _ => None,
            };
            budget.spend(1 + node.array_dimensions.len())?;
            let array_agreement = matches!(original.attribute("isArray"), Some("true" | "1"))
                != node.array_dimensions.is_empty();
            unresolved |= node
                .array_dimensions
                .iter()
                .any(|axis| axis.count.is_none());
            conflict |= functional_constraint_agreement == Some(false)
                || type_agreement == Some(false)
                || !array_agreement;
            unresolved |= functional_constraint_agreement.is_none() || type_agreement.is_none();
            budget.push(
                &mut attributes,
                Attribute {
                    node,
                    original,
                    resolved_type: None,
                    functional_constraint_agreement,
                    type_agreement,
                    array_agreement,
                },
            )?;
        }
        let mut observations = Vec::new();
        let applied = context.map_or(
            Ok(AppliedSubstitution {
                evidence: SubstitutionEvidence::Unknown,
                locator: None,
            }),
            |context| context.substitution(object, budget),
        )?;
        let substitution = applied.evidence;
        let has_control_model = self
            .conditions
            .iter()
            .any(|condition| condition.member.attribute("name") == Some("ctlModel"));
        let control_model = if has_control_model
            || self.conditions.iter().any(|condition| {
                matches!(
                    condition.rule,
                    Rule::Named {
                        name: "MFsbo" | "MFenhanced" | "MOsbo" | "MOenhanced",
                        ..
                    }
                )
            }) {
            match (context, set) {
                (Some(context), Some(set)) => context.control_model(object, self, set, budget)?,
                _ => None,
            }
        } else {
            None
        };
        let control_evidence = if !has_control_model {
            ControlModelEvidence::NotApplicable
        } else if let Some(declared) = control_model {
            ControlModelEvidence::Declared {
                declared,
                observation: context
                    .map_or(Ok(ControlModelObservation::Unestablished), |context| {
                        context.observed_control_model(budget)
                    })?,
            }
        } else {
            ControlModelEvidence::Unknown
        };
        for (index, condition) in self.conditions.iter().enumerate() {
            budget.spend(1)?;
            let evidence = match (condition.rule, context) {
                (Rule::Named { name, .. }, Some(_))
                    if matches!(name, "MFsbo" | "MFenhanced" | "MOsbo" | "MOenhanced") =>
                {
                    Evidence::Named {
                        name,
                        fact: control_model.map_or(Fact::Unknown, |value| {
                            if (matches!(name, "MFsbo" | "MOsbo")
                                && matches!(
                                    value,
                                    ControlModel::SelectNormal | ControlModel::SelectEnhanced
                                ))
                                || (matches!(name, "MFenhanced" | "MOenhanced")
                                    && matches!(
                                        value,
                                        ControlModel::DirectEnhanced | ControlModel::SelectEnhanced
                                    ))
                            {
                                Fact::True
                            } else {
                                Fact::False
                            }
                        }),
                    }
                }
                (
                    Rule::Named {
                        name: "MFsubst", ..
                    },
                    Some(_),
                ) => Evidence::Named {
                    name: "MFsubst",
                    fact: match substitution {
                        super::profile::SubstitutionEvidence::Unknown => Fact::Unknown,
                        super::profile::SubstitutionEvidence::Declared {
                            support: super::profile::Support::Supported,
                            ..
                        } => Fact::True,
                        super::profile::SubstitutionEvidence::Declared {
                            support: super::profile::Support::Unsupported,
                            ..
                        } => Fact::False,
                    },
                },
                (Rule::Named { name, .. }, Some(context)) if matches!(name, "MOln0" | "MFln0") => {
                    let node = context.logical_node;
                    budget.spend(
                        node.declared_class
                            .as_ref()
                            .map_or(1, |class| class.len() + 1),
                    )?;
                    Evidence::Named {
                        name,
                        fact: match node.declared_class.as_deref() {
                            Some("LLN0") => Fact::True,
                            Some(_) => Fact::False,
                            None => Fact::Unknown,
                        },
                    }
                }
                (Rule::Named { name, .. }, Some(context))
                    if matches!(name, "MOlnNs" | "MOdataNs")
                        && std::ptr::eq(object, context.object) =>
                {
                    budget.spend(3)?;
                    Evidence::Named {
                        name,
                        fact: if name == "MOlnNs" {
                            Context::difference(context.namespaces.ld, context.namespaces.ln)
                        } else {
                            Context::difference(context.namespaces.ln, context.namespaces.data)
                        },
                    }
                }
                _ => Evidence::Unknown,
            };
            budget.push(
                &mut observations,
                Observation {
                    member: condition.member,
                    instances: Instances::Single(counts[index]),
                    evidence,
                },
            )?;
        }
        let substitution_locator = if let Some(original) = applied.locator {
            budget.charge(original.len())?;
            let mut locator = String::new();
            locator
                .try_reserve_exact(original.len())
                .map_err(|_| Error::Capacity {
                    resource: "PICS original locator allocation",
                    limit: budget.limits.max_bytes,
                })?;
            locator.push_str(original);
            Some(locator.into_boxed_str())
        } else {
            None
        };
        let presence = self.validate_observations(&observations, budget)?;
        let profile_conflict = control_evidence.conflict()
            || matches!(
                substitution,
                super::profile::SubstitutionEvidence::Declared {
                    support: super::profile::Support::Unsupported,
                    observed_sv: true,
                    ..
                }
            );
        unresolved |= matches!(presence, Assessment::Indeterminate)
            || (context.is_some_and(|context| context.profile.is_some())
                && control_evidence.unresolved());
        (budget.checkpoint)()?;
        Ok(DataObject {
            attributes,
            presence,
            substitution,
            control_model: control_evidence,
            profile_conflict,
            substitution_locator,
            conflict,
            unresolved,
            reserved_bytes: budget.bytes,
        })
    }

    /// Assess every actual declared object against the complete sealed original LN lineage.
    /// Names are checked against all candidates; no longest-prefix or first-match policy exists.
    pub fn assess_declaration<'declaration>(
        &self,
        logical_node: &'declaration LogicalNode,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Declaration<'declaration, 'original>, Error> {
        let mut budget = self.operation_budget(limits, checkpoint)?;
        budget.charge(size_of::<Declaration<'declaration, 'original>>())?;
        self.assess_declaration_with_budget(logical_node, None, &mut budget)
    }

    /// Complete declared LN membership is inspected within the joined caller's single budget.
    pub(super) fn assess_declaration_with_budget<'declaration>(
        &self,
        logical_node: &'declaration LogicalNode,
        profile: Option<super::profile::Context<'declaration, '_>>,
        budget: &mut super::set::Budget<'_>,
    ) -> Result<Declaration<'declaration, 'original>, Error> {
        let limits = budget.limits;
        budget.spend(
            1usize
                .saturating_add(
                    logical_node
                        .declared_class
                        .as_ref()
                        .map_or(0, |name| name.len()),
                )
                .saturating_add(self.container.attribute("name").map_or(0, str::len)),
        )?;
        if self.container.kind() != Kind::LnClass
            || logical_node.declared_class.as_deref() != self.container.attribute("name")
        {
            return Err(Error::Reference {
                offset: self.container.offset(),
                reason: "instance assessment requires the exact declared concrete LN class",
            });
        }
        let mut families = Vec::new();
        for condition in &self.conditions {
            budget.spend(1)?;
            budget.push(
                &mut families,
                Family {
                    count: 0,
                    numbers: Vec::new(),
                    numbered: matches!(
                        condition.rule,
                        Rule::MandatoryMultiple
                            | Rule::OptionalMultiple
                            | Rule::MultipleRange { .. }
                            | Rule::SiblingMultiple { .. }
                    ),
                },
            )?;
        }
        let mut members = Vec::new();
        let mut cdc_conflict = false;
        let mut unresolved = false;
        for object in &logical_node.objects {
            budget.spend(1)?;
            let NodeKind::DataObject { cdc, .. } = &object.kind else {
                return Err(Error::Reference {
                    offset: self.container.offset(),
                    reason: "declared LN object has no data-object identity",
                });
            };
            let mut selected = None;
            for (index, condition) in self.conditions.iter().enumerate() {
                let name = condition.member.attribute("name").ok_or(Error::Reference {
                    offset: condition.member.offset(),
                    reason: "original data-object member lacks a name",
                })?;
                budget.spend(
                    1usize
                        .saturating_add(name.len())
                        .saturating_add(object.name.len().saturating_mul(3)),
                )?;
                let number = if object.name.as_ref() == name {
                    Some(None)
                } else if families[index].numbered {
                    match object.name.strip_prefix(name) {
                        Some(suffix)
                            if !suffix.is_empty()
                                && suffix.bytes().all(|byte| byte.is_ascii_digit()) =>
                        {
                            Some(Some(suffix.parse::<u32>().map_err(|_| {
                                Error::Reference {
                                    offset: condition.member.offset(),
                                    reason:
                                        "data-object instance number exceeds its supported range",
                                }
                            })?))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(number) = number {
                    if selected.replace((index, number)).is_some() {
                        return Err(Error::Duplicate {
                            offset: condition.member.offset(),
                        });
                    }
                }
            }
            let (index, number) = selected.ok_or(Error::Reference {
                offset: self.container.offset(),
                reason: "declared object has no unambiguous original member/naming rule",
            })?;
            let family = &mut families[index];
            family.count = family.count.checked_add(1).ok_or(Error::Capacity {
                resource: "declared member cardinality",
                limit: limits.max_work,
            })?;
            if family.numbered {
                budget.push(&mut family.numbers, number.unwrap_or(0))?;
            }
            let expected = self.conditions[index].member.attribute("type");
            budget.spend(
                1usize
                    .saturating_add(expected.map_or(0, str::len))
                    .saturating_add(cdc.as_ref().map_or(0, |value| value.len())),
            )?;
            let agreement = expected
                .zip(cdc.as_deref())
                .map(|(expected, actual)| expected == actual);
            cdc_conflict |= agreement == Some(false);
            unresolved |= agreement.is_none();
            budget.push(
                &mut members,
                Member {
                    object,
                    original: self.conditions[index].member,
                    number,
                    cdc_agreement: agreement,
                },
            )?;
        }
        for family in &mut families {
            budget.spend(
                family
                    .numbers
                    .len()
                    .saturating_mul(family.numbers.len().max(1).ilog2() as usize + 1)
                    .saturating_mul(2),
            )?;
            family.numbers.sort_unstable();
        }
        let root = match profile {
            Some(profile) => profile.root_logical_device(logical_node, budget)?,
            None => Fact::Unknown,
        };
        let mut observations = Vec::new();
        for (index, condition) in self.conditions.iter().enumerate() {
            budget.spend(1)?;
            let evidence = match condition.rule {
                Rule::Named {
                    name: "MOrootLD", ..
                } => Evidence::Named {
                    name: "MOrootLD",
                    fact: root,
                },
                Rule::Named { name, .. } if matches!(name, "MOln0" | "MFln0") => Evidence::Named {
                    name,
                    fact: if logical_node.declared_class.as_deref() == Some("LLN0") {
                        Fact::True
                    } else {
                        Fact::False
                    },
                },
                _ => Evidence::Unknown,
            };
            let instances = if families[index].numbered {
                Instances::Numbered(&families[index].numbers)
            } else {
                Instances::Single(families[index].count)
            };
            budget.push(
                &mut observations,
                Observation {
                    member: condition.member,
                    instances,
                    evidence,
                },
            )?;
        }
        let presence = self.validate_observations(&observations, budget)?;
        unresolved |= matches!(presence, Assessment::Indeterminate);
        (budget.checkpoint)()?;
        Ok(Declaration {
            members,
            presence,
            cdc_conflict,
            unresolved,
            reserved_bytes: budget.bytes,
        })
    }
}
