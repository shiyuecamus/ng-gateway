//! Actual namespace values bind exact pins without creating an edition or inheritance authority.

use super::{Binding, Name};
use crate::{
    engineering::{
        namespace::{
            observation::{Evidence, ReadEvidence, SelectionEvidence, State, TypeEvidence},
            Attribute, Declarations, Resolution,
        },
        MmsScalar, NodeKind, ValueType,
    },
    mms::data::Data,
    nsd::{
        set::{Budget, Limits, NamespaceSet},
        ComponentIdentity, Error,
    },
};
use std::mem::size_of;

/// Missing independent facts never acquire a namespace default or a source edition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unknown {
    TypeUnobserved,
    ScopeAbsent,
    AttributeAbsent,
    FunctionalConstraintAbsent,
    ReadUnobserved,
    ReadFailure,
    SelectionUnavailable,
    SelectionRequired,
    MissingValue,
    UnspecifiedRevision,
    MissingOriginal,
}

/// Established incompatibilities remain distinct from unknown evidence and native raw values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    PrimitiveRepresentation,
    AttributeArray,
    SelectionInvalid,
    ValueRepresentation,
    NamespaceSyntax,
    OriginalPurpose,
}

/// One concrete observed name binds only the exact admitted data original.
#[derive(Clone, Copy)]
pub enum Reference<'original> {
    Matched(&'original ComponentIdentity),
    Unknown(Unknown),
    Conflict(Conflict),
}

/// Original lexical declaration comparison never manufactures inherited or grouped values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comparison {
    Agreement,
    Conflict,
    Unknown(ComparisonUnknown),
}

/// The missing operand in a lexical comparison remains explicit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComparisonUnknown {
    ActualValueUnproven,
    DeclarationAbsent,
    DeclarationUnobserved,
    DeclarationUnspecified,
    SettingGroup,
}

/// Exact original binding and lexical comparison are independent; neither grants runtime authority.
#[derive(Clone, Copy)]
pub struct Field<'original> {
    pub reference: Reference<'original>,
    pub comparison: Comparison,
}

/// All four observed levels share one cumulative work/bytes/cancellation envelope.
pub struct Assessment<'original> {
    pub ld: Field<'original>,
    pub ln: Field<'original>,
    pub data: Field<'original>,
    pub cdc: Field<'original>,
    pub work_used: usize,
    /// Newly admitted descriptors, excluding the set's already retained original graph owners.
    pub reserved_bytes: usize,
}

impl<'original> NamespaceSet<'original> {
    /// Bind actual selected scalar EX values and compare only exact original unique declarations.
    /// Absent attributes, arrays, failed reads and missing pins never inherit or select defaults.
    pub fn bind_observed_namespaces(
        &self,
        declaration: &Declarations<'_>,
        observation: &Evidence<'_>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Assessment<'original>, Error> {
        let mut budget = self.assessment_budget(limits, checkpoint)?;
        budget.charge(size_of::<Assessment<'original>>())?;
        let result = Assessment {
            ld: self.observed_field(&declaration.ld, observation.ld, &mut budget)?,
            ln: self.observed_field(&declaration.ln, observation.ln, &mut budget)?,
            data: self.observed_field(&declaration.data, observation.data, &mut budget)?,
            cdc: self.observed_field(&declaration.cdc, observation.cdc, &mut budget)?,
            work_used: budget.work,
            reserved_bytes: budget.bytes - self.reserved_bytes(),
        };
        (budget.checkpoint)()?;
        Ok(result)
    }

    /// Resolve the actual native value before lookup; independent raw facts remain in Evidence.
    fn observed_field(
        &self,
        declaration: &Attribute<'_>,
        observation: State<'_>,
        budget: &mut Budget<'_>,
    ) -> Result<Field<'original>, Error> {
        budget.spend(1)?;
        let lexical = match observation.lexical() {
            Ok(value) => value,
            Err(reference) => {
                return Ok(Field {
                    reference,
                    comparison: Comparison::Unknown(ComparisonUnknown::ActualValueUnproven),
                })
            }
        };
        budget.spend(lexical.len())?;
        let reference = match Name::try_from(lexical) {
            Ok(name) => match self.bind_name(name, budget) {
                Ok(Binding::Matched(component)) => Reference::Matched(component),
                Ok(Binding::UnspecifiedRevision) => {
                    Reference::Unknown(Unknown::UnspecifiedRevision)
                }
                Ok(Binding::Missing) => Reference::Unknown(Unknown::MissingOriginal),
                Err(Error::NamespacePurpose { .. }) => {
                    Reference::Conflict(Conflict::OriginalPurpose)
                }
                Err(error) => return Err(error),
            },
            Err(Error::Invalid { .. } | Error::Unsupported { .. }) => {
                Reference::Conflict(Conflict::NamespaceSyntax)
            }
            Err(error) => return Err(error),
        };
        let comparison = match declaration.resolution {
            Resolution::Absent => Comparison::Unknown(ComparisonUnknown::DeclarationAbsent),
            Resolution::Unobserved => Comparison::Unknown(ComparisonUnknown::DeclarationUnobserved),
            Resolution::Unspecified => {
                Comparison::Unknown(ComparisonUnknown::DeclarationUnspecified)
            }
            Resolution::SettingGroupRequired => {
                Comparison::Unknown(ComparisonUnknown::SettingGroup)
            }
            Resolution::Unique(value) => {
                budget.spend(value.lexical.len().saturating_add(lexical.len()))?;
                if value.lexical.as_ref() == lexical {
                    Comparison::Agreement
                } else {
                    Comparison::Conflict
                }
            }
        };
        Ok(Field {
            reference,
            comparison,
        })
    }
}

impl State<'_> {
    /// Actual primitive/type, FCD read and concrete selection must all establish one native string.
    fn lexical(&self) -> Result<&str, Reference<'static>> {
        match self.type_evidence {
            TypeEvidence::Unobserved => return Err(Reference::Unknown(Unknown::TypeUnobserved)),
            TypeEvidence::ScopeAbsent => return Err(Reference::Unknown(Unknown::ScopeAbsent)),
            TypeEvidence::AttributeAbsent => {
                return Err(Reference::Unknown(Unknown::AttributeAbsent))
            }
            TypeEvidence::FunctionalConstraintAbsent => {
                return Err(Reference::Unknown(Unknown::FunctionalConstraintAbsent))
            }
            TypeEvidence::Present { node, projection } => {
                if !matches!(
                    node.kind,
                    NodeKind::Value(ValueType::Observed(MmsScalar::VisibleString(_)))
                ) {
                    return Err(Reference::Conflict(Conflict::PrimitiveRepresentation));
                }
                if !projection.array_dimensions.is_empty() {
                    return Err(Reference::Conflict(Conflict::AttributeArray));
                }
            }
        }
        match self.selection {
            SelectionEvidence::Unavailable => {
                return Err(Reference::Unknown(Unknown::SelectionUnavailable))
            }
            SelectionEvidence::Required => {
                return Err(Reference::Unknown(Unknown::SelectionRequired))
            }
            SelectionEvidence::Invalid => {
                return Err(Reference::Conflict(Conflict::SelectionInvalid))
            }
            SelectionEvidence::Concrete => {}
        }
        match self.read_evidence {
            ReadEvidence::Unobserved => return Err(Reference::Unknown(Unknown::ReadUnobserved)),
            ReadEvidence::Failure(_) => return Err(Reference::Unknown(Unknown::ReadFailure)),
            ReadEvidence::Success => {}
        }
        match self.value {
            Some(Data::VisibleString(value)) => Ok(value),
            Some(_) => Err(Reference::Conflict(Conflict::ValueRepresentation)),
            None => Err(Reference::Unknown(Unknown::MissingValue)),
        }
    }
}
