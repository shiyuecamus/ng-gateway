//! Presence declarations retain original namespace/arguments and never turn unknown context into permission.

use super::{
    set::{Budget, Limits},
    Definition, Error, Kind, PublicationStage,
};
use crate::nsd::facets;
use std::{
    mem::{self, size_of},
    ptr,
};

/// An inspected presence table publication is explicitly selected, never inferred from NSD grammar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleSet {
    /// IEC TR 61850-90-10:2017 Edition 1.0, informative Annex B, Table B.1.
    /// Its claimed base-clause identity is not an independently verified normative edition.
    Tr9010Edition1,
    /// IEC 61850-7-1:2011/AMD1:2020, replacement condition table after Figure 64.
    /// Also includes the IEC 61850-7-2 MO sibling rule confirmed by TISSUEs 1623 and 1699.
    /// Unreviewed conditions stay unknown.
    Iec71Amendment2020,
}

/// Normal and derived-statistical presence columns are independently declared contracts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Usage {
    /// Non-derived statistical/data-object or attribute presence.
    Normal,
    /// The original dsPresCond column, applicable only to a data object.
    DerivedStatistics,
}

/// A condition's semantic family remains distinct from its supplied context facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule<'original> {
    /// Exactly one element is mandatory.
    Mandatory,
    /// At most one element is optional.
    Optional,
    /// No element may exist.
    Forbidden,
    /// This declaration does not apply to the selected usage.
    NotApplicable,
    /// One or more positively numbered instances are mandatory.
    MandatoryMultiple,
    /// Zero or more positively numbered instances may exist.
    OptionalMultiple,
    /// Numbered instances must remain inside the original inclusive range.
    MultipleRange {
        mandatory: bool,
        minimum: u32,
        maximum: u32,
    },
    /// Presence depends on a named sibling; the original true/false outcomes are explicit.
    Sibling {
        name: &'original str,
        present: Requirement,
        absent: Requirement,
    },
    /// One or more positively numbered instances depend on this exact sibling.
    SiblingMultiple { name: &'original str },
    /// An independently established contextual predicate retains its exact condition identity.
    Named {
        name: &'original str,
        satisfied: Requirement,
        unsatisfied: Requirement,
    },
    /// A text condition requires explicit evidence from its declared condition identifier.
    Text {
        condition: u32,
        satisfied: Requirement,
        unsatisfied: Requirement,
    },
    /// Group constraints are evaluated only against the complete relevant sibling set.
    Group {
        condition: Group,
        number: Option<u32>,
    },
    /// A named contextual rule cannot be evaluated from the condition name alone.
    Context { name: &'original str },
}

/// Single-element outcomes do not imply complete class/instance conformance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Requirement {
    /// One matching element must exist.
    Mandatory,
    /// Zero or one matching element may exist.
    Optional,
    /// No matching element may exist.
    Forbidden,
}

/// Evidence may establish a predicate or leave it unknown; absent evidence is not false.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fact {
    /// Explicitly established true in this instance/profile context.
    True,
    /// Explicitly established false in this instance/profile context.
    False,
    /// Context has not established this predicate.
    Unknown,
}

/// A supplied predicate carries its original sibling/condition identity, not a bare boolean.
#[derive(Clone, Copy)]
pub enum Evidence<'context> {
    /// Presence established for this exact sibling name in the relevant complete instance context.
    Sibling { name: &'context str, fact: Fact },
    /// A documented textual predicate established for the original condition identifier.
    Text {
        condition: u32,
        documentation: Option<&'context str>,
        fact: Fact,
    },
    /// A verified named predicate established in the relevant instance/profile context.
    Named { name: &'context str, fact: Fact },
    /// No context evidence has been established.
    Unknown,
}

/// Typed evaluation keeps multiplicity/group obligations and unknown context separate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// One element follows the established mandatory/optional/forbidden requirement.
    Single(Requirement),
    /// Instances must be positively numbered and obey the inclusive original bounds.
    Numbered {
        mandatory: bool,
        minimum: u32,
        maximum: Option<u32>,
    },
    /// Complete sibling/group membership is required before validation can finish.
    Group {
        condition: Group,
        number: Option<u32>,
    },
    /// This original declaration does not apply to the selected context.
    NotApplicable,
    /// A specific named/numbered predicate still needs context evidence.
    Unknown,
}

impl Rule<'_> {
    /// Evaluate only a supplied predicate; callers separately prove its matching original context.
    /// Group outcomes and unsupported contextual semantics are never collapsed to Optional.
    fn evaluate(self, fact: Fact) -> Outcome {
        match self {
            Self::Mandatory => Outcome::Single(Requirement::Mandatory),
            Self::Optional => Outcome::Single(Requirement::Optional),
            Self::Forbidden => Outcome::Single(Requirement::Forbidden),
            Self::NotApplicable => Outcome::NotApplicable,
            Self::MandatoryMultiple => Outcome::Numbered {
                mandatory: true,
                minimum: 1,
                maximum: None,
            },
            Self::OptionalMultiple => Outcome::Numbered {
                mandatory: false,
                minimum: 1,
                maximum: None,
            },
            Self::MultipleRange {
                mandatory,
                minimum,
                maximum,
            } => Outcome::Numbered {
                mandatory,
                minimum,
                maximum: Some(maximum),
            },
            Self::Sibling {
                present, absent, ..
            }
            | Self::Text {
                satisfied: present,
                unsatisfied: absent,
                ..
            }
            | Self::Named {
                satisfied: present,
                unsatisfied: absent,
                ..
            } => match fact {
                Fact::True => Outcome::Single(present),
                Fact::False => Outcome::Single(absent),
                Fact::Unknown => Outcome::Unknown,
            },
            Self::SiblingMultiple { .. } => match fact {
                Fact::True => Outcome::Numbered {
                    mandatory: true,
                    minimum: 1,
                    maximum: None,
                },
                Fact::False => Outcome::Single(Requirement::Forbidden),
                Fact::Unknown => Outcome::Unknown,
            },
            Self::Group { condition, number } => Outcome::Group { condition, number },
            Self::Context { .. } => Outcome::Unknown,
        }
    }
}

impl Condition<'_> {
    /// Evaluate only evidence matching the original predicate identity; mismatches fail closed.
    pub fn evaluate(&self, evidence: Evidence<'_>) -> Result<Outcome, Error> {
        let fact = match (self.rule, evidence) {
            (_, Evidence::Unknown) => Fact::Unknown,
            (Rule::Sibling { name, .. }, Evidence::Sibling { name: actual, fact })
            | (Rule::SiblingMultiple { name }, Evidence::Sibling { name: actual, fact })
                if name == actual =>
            {
                fact
            }
            (
                Rule::Text { condition, .. },
                Evidence::Text {
                    condition: actual,
                    documentation,
                    fact,
                },
            ) if condition == actual && documentation == self.argument_documentation => fact,
            (Rule::Named { name, .. }, Evidence::Named { name: actual, fact })
                if name == actual =>
            {
                fact
            }
            _ => {
                return Err(Error::Reference {
                    offset: self.member.offset(),
                    reason: "presence predicate evidence does not match the original condition",
                })
            }
        };
        Ok(self.rule.evaluate(fact))
    }
}

/// Exact original group relationships; group membership is not inferred from names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    /// At least one marked member of this group is present.
    AtLeastOne,
    /// At most one marked member is present.
    AtMostOne,
    /// All or none of the group's members are present.
    AllOrNone,
    /// All members of exactly one group are present.
    AllOnlyOne,
}

/// Parsing binds a condition to its actual original member and condition definition.
pub struct Condition<'original> {
    /// Original member, including namespace and exact source offset.
    pub member: Definition<'original>,
    /// Original namespace/service definition establishing the condition name.
    pub definition: Definition<'original>,
    /// Independently selected normal/statistical column.
    pub usage: Usage,
    /// Exact supplied argument text; contextual rules never lose unresolved parameters.
    pub arguments: Option<&'original str>,
    /// Exact documentation identifier for the selected argument column, if originally declared.
    pub argument_documentation: Option<&'original str>,
    /// Caller-selected verified presence semantics, independent of a component/schema release.
    pub rules: RuleSet,
    /// Typed condition and borrowed original arguments.
    pub rule: Rule<'original>,
}

/// An observation distinguishes a complete absence from an unobserved instance set.
#[derive(Clone, Copy)]
pub enum Instances<'instance> {
    /// This member's complete instance set has not been established.
    Unknown,
    /// Count of unnumbered elements; duplicate single elements remain visible.
    Single(usize),
    /// Complete, strictly increasing instance numbers from the canonical instance index.
    Numbered(&'instance [u32]),
}

impl Instances<'_> {
    /// Cardinality is known only for a complete observation.
    fn count(self) -> Option<usize> {
        match self {
            Self::Unknown => None,
            Self::Single(count) => Some(count),
            Self::Numbered(numbers) => Some(numbers.len()),
        }
    }
}

/// One observation is bound to the original declaration, not only its display name.
pub struct Observation<'original, 'instance> {
    /// Exact declaration from Scope::conditions, in the same complete order.
    pub member: Definition<'original>,
    /// Observed complete cardinality/numbering, or explicit missing evidence.
    pub instances: Instances<'instance>,
    /// Context facts for named/text predicates; sibling facts are computed from this scope.
    pub evidence: Evidence<'instance>,
}

/// A known presence violation remains distinct from malformed input and unknown context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Violation {
    /// A mandatory element or mandatory numbered family is absent.
    Missing,
    /// An optional/single element has more than one instance.
    Cardinality,
    /// A forbidden or non-applicable element is present.
    Forbidden,
    /// A numbered family is unnumbered, non-positive, repeated, unordered or outside its range.
    Numbering,
    /// A complete group does not satisfy its declared relationship.
    Group,
}

/// Presence satisfaction grants neither runtime support nor complete IEC conformance.
pub enum Assessment<'original> {
    /// All declared presence constraints have complete, satisfying evidence.
    Satisfied,
    /// At least one original condition or instance observation remains unknown.
    Indeterminate,
    /// A known violation retains the original declaration that owns it.
    Violated {
        member: Definition<'original>,
        violation: Violation,
    },
}

/// A compiler-owned group contains the complete original membership, never a caller subset.
pub(super) struct GroupConstraint {
    pub(super) rule: Group,
    pub(super) number: Option<u32>,
    pub(super) members: Vec<usize>,
}

/// A complete original container/lineage fixes the membership used by presence validation.
pub struct Scope<'original> {
    pub(super) container: Definition<'original>,
    pub(super) conditions: Vec<Condition<'original>>,
    pub(super) sibling_indexes: Vec<Option<usize>>,
    pub(super) groups: Vec<GroupConstraint>,
    pub(super) reserved_bytes: usize,
    pub(super) namespace_count: usize,
    pub(super) required_depth: usize,
}

impl<'original> Scope<'original> {
    /// Borrow the selected original container; inherited members retain their own originals.
    pub fn container(&self) -> Definition<'original> {
        self.container
    }

    /// Complete, immutable declaration order required by the observation contract.
    pub fn conditions(&self) -> &[Condition<'original>] {
        &self.conditions
    }

    /// Validate every original member and group without allocating or trusting a supplied subset.
    /// Ordered numbering permits linear duplicate/range checks; unknowns cannot grant satisfaction.
    pub fn validate(
        &self,
        observations: &[Observation<'original, '_>],
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Assessment<'original>, Error> {
        let mut budget = self.operation_budget(limits, checkpoint)?;
        self.validate_observations(observations, &mut budget)
    }

    /// Construct a shared authority envelope including every retained original and scope index.
    pub(super) fn operation_budget<'checkpoint>(
        &self,
        limits: Limits,
        checkpoint: &'checkpoint mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Budget<'checkpoint>, Error> {
        checkpoint()?;
        if limits.max_work == 0
            || limits.max_bytes == 0
            || limits.max_depth == 0
            || limits.max_depth > 512
            || limits.max_namespaces == 0
            || limits.max_namespaces > 256
        {
            return Err(Error::Invalid {
                offset: self.container.offset(),
                reason: "invalid presence validation limits",
            });
        }
        if self.namespace_count > limits.max_namespaces {
            return Err(Error::Capacity {
                resource: "presence validation namespaces",
                limit: limits.max_namespaces,
            });
        }
        if self.required_depth > limits.max_depth {
            return Err(Error::Capacity {
                resource: "presence validation depth",
                limit: limits.max_depth,
            });
        }
        let budget = Budget {
            limits,
            bytes: self.reserved_bytes,
            work: 0,
            checkpoint,
        };
        Ok(budget)
    }

    /// Validate complete borrowed observations inside the caller's cumulative construction budget.
    pub(super) fn validate_observations(
        &self,
        observations: &[Observation<'original, '_>],
        budget: &mut Budget<'_>,
    ) -> Result<Assessment<'original>, Error> {
        if observations.len() != self.conditions.len() {
            return Err(Error::Reference {
                offset: self.container.offset(),
                reason: "presence observations omit or add original scope members",
            });
        }
        budget.charge(
            size_of::<Assessment<'original>>().saturating_add(mem::size_of_val(observations)),
        )?;
        let mut violated = None;
        let mut pending = false;
        for (index, (condition, observation)) in
            self.conditions.iter().zip(observations).enumerate()
        {
            budget.spend(1)?;
            if !ptr::eq(condition.member.document, observation.member.document)
                || condition.member.index != observation.member.index
            {
                return Err(Error::Reference {
                    offset: observation.member.offset(),
                    reason: "presence observation is bound to a different original declaration",
                });
            }
            let evidence = if let Some(sibling) = self.sibling_indexes[index] {
                if !matches!(observation.evidence, Evidence::Unknown) {
                    return Err(Error::Reference {
                        offset: observation.member.offset(),
                        reason: "scope sibling predicates must come from the complete observations",
                    });
                }
                let name =
                    self.conditions[sibling]
                        .member
                        .attribute("name")
                        .ok_or(Error::Reference {
                            offset: condition.member.offset(),
                            reason: "original presence sibling has no name",
                        })?;
                Evidence::Sibling {
                    name,
                    fact: match observations[sibling].instances.count() {
                        Some(0) => Fact::False,
                        Some(_) => Fact::True,
                        None => Fact::Unknown,
                    },
                }
            } else {
                observation.evidence
            };
            budget.spend(
                1usize
                    .saturating_add(match condition.rule {
                        Rule::Sibling { name, .. }
                        | Rule::SiblingMultiple { name }
                        | Rule::Named { name, .. } => name.len(),
                        _ => 0,
                    })
                    .saturating_add(match evidence {
                        Evidence::Sibling { name, .. } | Evidence::Named { name, .. } => name.len(),
                        Evidence::Text { documentation, .. } => documentation
                            .map_or(0, str::len)
                            .saturating_add(condition.argument_documentation.map_or(0, str::len)),
                        _ => 0,
                    }),
            )?;
            let outcome = condition.evaluate(evidence)?;
            let mut local = None;
            if let Instances::Numbered(numbers) = observation.instances {
                budget.charge(mem::size_of_val(numbers))?;
                let mut previous = 0;
                for &number in numbers {
                    budget.spend(1)?;
                    if number == 0 || number <= previous {
                        local = Some(Violation::Numbering);
                    }
                    if let Outcome::Numbered {
                        minimum, maximum, ..
                    } = outcome
                    {
                        if number < minimum || maximum.is_some_and(|maximum| number > maximum) {
                            local = Some(Violation::Numbering);
                        }
                    }
                    previous = number;
                }
            }
            local = local.or(match (outcome, observation.instances.count()) {
                (Outcome::Unknown, _) | (_, None) => {
                    pending = true;
                    None
                }
                (Outcome::Single(Requirement::Mandatory), Some(0)) => Some(Violation::Missing),
                (Outcome::Single(Requirement::Forbidden) | Outcome::NotApplicable, Some(count))
                    if count > 0 =>
                {
                    Some(Violation::Forbidden)
                }
                (Outcome::Single(_) | Outcome::Group { .. }, Some(count)) if count > 1 => {
                    Some(Violation::Cardinality)
                }
                (Outcome::Single(_) | Outcome::Group { .. }, Some(count))
                    if count > 0 && matches!(observation.instances, Instances::Numbered(_)) =>
                {
                    Some(Violation::Numbering)
                }
                (
                    Outcome::Numbered {
                        mandatory: true, ..
                    },
                    Some(0),
                ) => Some(Violation::Missing),
                (Outcome::Numbered { .. }, Some(count))
                    if count > 0 && !matches!(observation.instances, Instances::Numbered(_)) =>
                {
                    Some(Violation::Numbering)
                }
                _ => None,
            });
            if violated.is_none() {
                violated = local.map(|violation| (index, violation));
            }
        }
        let mut complete_exclusive = 0;
        let mut possible_exclusive = 0;
        let mut exclusive_owner = None;
        for group in &self.groups {
            let mut present = 0;
            let mut absent = 0;
            let mut unknown = 0;
            for &index in &group.members {
                budget.spend(1)?;
                match observations[index].instances.count() {
                    Some(0) => absent += 1,
                    Some(_) => present += 1,
                    None => unknown += 1,
                }
            }
            let invalid = match group.rule {
                Group::AtLeastOne => present == 0 && unknown == 0,
                Group::AtMostOne => present > 1,
                Group::AllOrNone => present > 0 && absent > 0,
                Group::AllOnlyOne => {
                    exclusive_owner = exclusive_owner.or(group.members.first().copied());
                    if present == group.members.len() {
                        complete_exclusive += 1;
                    }
                    if absent == 0 {
                        possible_exclusive += 1;
                    }
                    present > 0 && absent > 0
                }
            };
            if invalid && violated.is_none() {
                violated = group
                    .members
                    .first()
                    .copied()
                    .map(|index| (index, Violation::Group));
            }
            pending |= match group.rule {
                Group::AtLeastOne => present == 0 && unknown > 0,
                Group::AtMostOne => present + unknown > 1 && unknown > 0,
                Group::AllOrNone | Group::AllOnlyOne => unknown > 0,
            };
        }
        if let Some(index) = exclusive_owner {
            if (complete_exclusive > 1 || possible_exclusive == 0) && violated.is_none() {
                violated = Some((index, Violation::Group));
            }
        }
        (budget.checkpoint)()?;
        Ok(match violated {
            Some((index, violation)) => Assessment::Violated {
                member: self.conditions[index].member,
                violation,
            },
            None if pending => Assessment::Indeterminate,
            None => Assessment::Satisfied,
        })
    }
}

/// A parsed member condition cannot be manufactured by a detached condition-name string.
impl<'original> TryFrom<(Definition<'original>, Definition<'original>, Usage, RuleSet)>
    for Condition<'original>
{
    type Error = Error;

    fn try_from(
        (member, definition, usage, rules): (
            Definition<'original>,
            Definition<'original>,
            Usage,
            RuleSet,
        ),
    ) -> Result<Self, Error> {
        if definition.kind() != Kind::PresenceCondition {
            return Err(Error::Reference {
                offset: definition.offset(),
                reason: "presence condition has the wrong original category",
            });
        }
        if !matches!(
            member.kind(),
            Kind::DataObject
                | Kind::DataAttribute
                | Kind::SubDataAttribute
                | Kind::SubDataObject
                | Kind::ServiceParameter
                | Kind::ServiceDataAttribute
        ) {
            return Err(Error::Reference {
                offset: member.offset(),
                reason: "presence condition needs an original object or attribute member",
            });
        }
        let (condition, args) = match usage {
            Usage::Normal => (
                member.attribute("presCond").unwrap_or("M"),
                member.attribute("presCondArgs"),
            ),
            Usage::DerivedStatistics => {
                if member.kind() != Kind::DataObject {
                    return Err(Error::Reference {
                        offset: member.offset(),
                        reason: "derived statistics presence requires a data-object declaration",
                    });
                }
                (
                    member.attribute("dsPresCond").unwrap_or("M"),
                    member.attribute("dsPresCondArgs"),
                )
            }
        };
        if definition.attribute("name") != Some(condition) {
            return Err(Error::Reference {
                offset: member.offset(),
                reason: "presence condition name disagrees with the scoped original definition",
            });
        }
        let required = || {
            args.filter(|value| !value.is_empty())
                .ok_or(Error::Reference {
                    offset: member.offset(),
                    reason: "presence condition argument is absent",
                })
        };
        let number = |value: &str| -> Result<u32, Error> {
            let value = value.trim_matches(facets::whitespace);
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(Error::Reference {
                    offset: member.offset(),
                    reason: "presence condition needs a positive decimal argument",
                });
            }
            value
                .parse::<u32>()
                .ok()
                .filter(|value| *value > 0)
                .ok_or(Error::Reference {
                    offset: member.offset(),
                    reason: "presence condition argument is outside its positive range",
                })
        };
        let owner = definition.component();
        let standard = owner.is_some_and(|component| {
            component.namespace.id.as_ref() == "IEC 61850-7-2"
                && component.namespace.version == 2007
        });
        let rule = if !standard {
            Rule::Context { name: condition }
        } else if rules == RuleSet::Iec71Amendment2020 {
            let amended = owner.is_some_and(|component| component.namespace.revision == 'B');
            match (amended, condition) {
                (true, "M") => Rule::Mandatory,
                (true, "O") => Rule::Optional,
                (true, "MO")
                    if definition.attribute("argument") == Some("sibling")
                        && owner.is_some_and(|component| {
                            component.publication_stage == PublicationStage::Is
                        }) =>
                {
                    Rule::Sibling {
                        name: required()?,
                        present: Requirement::Mandatory,
                        absent: Requirement::Optional,
                    }
                }
                (true, "MOsbo" | "MOenhanced" | "MOdataNs" | "MFsubst") => Rule::Named {
                    name: condition,
                    satisfied: Requirement::Mandatory,
                    unsatisfied: if condition == "MFsubst" {
                        Requirement::Forbidden
                    } else {
                        Requirement::Optional
                    },
                },
                _ => Rule::Context { name: condition },
            }
        } else {
            match condition {
                "M" => Rule::Mandatory,
                "O" => Rule::Optional,
                "F" => Rule::Forbidden,
                "na" => Rule::NotApplicable,
                "Mmulti" => Rule::MandatoryMultiple,
                "Omulti" => Rule::OptionalMultiple,
                "MmultiRange" | "OmultiRange" => {
                    let (minimum, maximum) =
                        required()?.split_once(',').ok_or(Error::Reference {
                            offset: member.offset(),
                            reason: "presence range needs exactly two bounds",
                        })?;
                    let minimum = number(minimum)?;
                    let maximum = number(maximum)?;
                    if minimum > maximum {
                        return Err(Error::Reference {
                            offset: member.offset(),
                            reason: "presence range is inverted",
                        });
                    }
                    Rule::MultipleRange {
                        mandatory: condition == "MmultiRange",
                        minimum,
                        maximum,
                    }
                }
                "MF" | "MO" | "OM" | "FM" => {
                    let name = required()?;
                    let (present, absent) = match condition {
                        "MF" => (Requirement::Mandatory, Requirement::Forbidden),
                        "MO" => (Requirement::Mandatory, Requirement::Optional),
                        "OM" => (Requirement::Optional, Requirement::Mandatory),
                        "FM" => (Requirement::Forbidden, Requirement::Mandatory),
                        _ => (Requirement::Forbidden, Requirement::Mandatory),
                    };
                    Rule::Sibling {
                        name,
                        present,
                        absent,
                    }
                }
                "MOcond" | "MFcond" | "OFcond" => Rule::Text {
                    condition: number(required()?)?,
                    satisfied: if condition == "OFcond" {
                        Requirement::Optional
                    } else {
                        Requirement::Mandatory
                    },
                    unsatisfied: if condition == "MOcond" {
                        Requirement::Optional
                    } else {
                        Requirement::Forbidden
                    },
                },
                "MmultiF" => Rule::SiblingMultiple { name: required()? },
                "MFsubst" | "MOln0" | "MFln0" | "MOlnNs" | "MOdataNs" | "MFscaledAV"
                | "MFscaledMagV" | "MFscaledAngV" | "MOrms" | "MOrootLD" | "MOoperTm" | "MFsbo"
                | "MFenhanced" => Rule::Named {
                    name: condition,
                    satisfied: Requirement::Mandatory,
                    unsatisfied: match condition {
                        "MOln0" | "MOlnNs" | "MOdataNs" | "MOrms" | "MOrootLD" | "MOoperTm" => {
                            Requirement::Optional
                        }
                        _ => Requirement::Forbidden,
                    },
                },
                "AtLeastOne" | "AtMostOne" | "AllOrNonePerGroup" | "AllOnlyOneGroup" => {
                    let group = match condition {
                        "AtLeastOne" => Group::AtLeastOne,
                        "AtMostOne" => Group::AtMostOne,
                        "AllOrNonePerGroup" => Group::AllOrNone,
                        _ => Group::AllOnlyOne,
                    };
                    Rule::Group {
                        condition: group,
                        number: if condition == "AtMostOne" {
                            None
                        } else {
                            Some(number(required()?)?)
                        },
                    }
                }
                _ => Rule::Context { name: condition },
            }
        };
        if matches!(
            rule,
            Rule::Mandatory
                | Rule::Optional
                | Rule::Forbidden
                | Rule::NotApplicable
                | Rule::MandatoryMultiple
                | Rule::OptionalMultiple
                | Rule::Named { .. }
                | Rule::Group { number: None, .. }
        ) && args.is_some()
        {
            return Err(Error::Reference {
                offset: member.offset(),
                reason: "unparameterized presence condition has unexpected arguments",
            });
        }
        Ok(Self {
            member,
            definition,
            usage,
            arguments: args,
            argument_documentation: member.attribute(match usage {
                Usage::Normal => "presCondArgsID",
                Usage::DerivedStatistics => "dsPresCondArgsID",
            }),
            rules,
            rule,
        })
    }
}
