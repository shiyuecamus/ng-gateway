//! Effective namespace evidence under an explicitly established hierarchy rule basis.

use super::{
    observed::{Assessment as Binding, Conflict, Reference, Unknown as BindingUnknown},
    Level, Rules,
};
use crate::{
    engineering::namespace::observation::{
        Evidence, ReadEvidence, SelectionEvidence, State as ObservedState, TypeEvidence,
    },
    nsd::{
        set::{Limits, NamespaceSet},
        ComponentIdentity, Error,
    },
};
use std::mem::size_of;

/// Exact provenance distinguishes a native read from hierarchy and definition defaults.
#[derive(Clone, Copy)]
pub enum Origin<'original> {
    /// This level supplied the actual namespace string.
    Observed(Level),
    /// A complete absent attribute inherits the actual string from this level.
    Hierarchy(Level),
    /// Exact imported CDC definition supplies the owner; the actual context remains independent.
    Definition {
        namespace: &'original ComponentIdentity,
        observed_level: Level,
    },
}

/// A known original owner retains the proof that supplied its effective namespace.
#[derive(Clone, Copy)]
pub struct Value<'original> {
    pub component: &'original ComponentIdentity,
    pub origin: Origin<'original>,
}

/// Source facts and missing applicability remain distinct from an established hierarchy result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unknown {
    Binding(BindingUnknown),
    ProfileUnestablished,
    ParentUnestablished,
    CdcDefinitionUnestablished,
}

/// Effective evidence never replaces the independent explicit field/type/read/selection facts.
#[derive(Clone, Copy)]
pub enum State<'original> {
    Known(Value<'original>),
    Unknown(Unknown),
    Conflict(Conflict),
}

/// Four effective levels share the original set's work/byte/final cancellation envelope.
pub struct Assessment<'original> {
    pub ld: State<'original>,
    pub ln: State<'original>,
    pub data: State<'original>,
    pub cdc: State<'original>,
    pub work_used: usize,
    pub reserved_bytes: usize,
}

/// Hierarchy applicability and exact selected type context are distinct from explicit namespace reads.
pub struct Context<'context, 'model> {
    /// Independently established applicable hierarchy rule book.
    pub rules: Option<Rules>,
    /// Complete selected declaration retains the actual DO/SDO depth and CDC name.
    pub declaration: &'context crate::engineering::namespace::Declarations<'model>,
}

impl<'original> NamespaceSet<'original> {
    /// Use absent complete actual attributes only after the caller establishes applicable rules.
    /// Unread/failed/unselected/present fields never inherit. Nested DATA and CDC defaults
    /// require their independent complete definition/instance qualification.
    pub fn effective_observed_namespaces(
        &self,
        binding: &Binding<'original>,
        observation: &Evidence<'_>,
        context: Context<'_, '_>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Assessment<'original>, Error> {
        let Context { rules, declaration } = context;
        let object_depth = declaration.object_depth;
        let cdc_name = match &declaration.object.kind {
            crate::engineering::NodeKind::DataObject { cdc, .. } => cdc.as_deref(),
            _ => None,
        };
        let mut budget = self.assessment_budget(limits, checkpoint)?;
        budget.charge(size_of::<Assessment<'original>>())?;
        budget.spend(4_usize.saturating_add(object_depth))?;
        if object_depth == 0 || object_depth > limits.max_depth {
            return Err(Error::Capacity {
                resource: "effective namespace object depth",
                limit: limits.max_depth,
            });
        }
        let ld = State::from((binding.ld.reference, Level::LogicalDevice));
        let ln = match (rules, observation.ln.can_inherit()) {
            (None, true) => State::Unknown(Unknown::ProfileUnestablished),
            (Some(Rules::Iec71Edition2), true) => ld.inherited(),
            _ => State::from((binding.ln.reference, Level::LogicalNode)),
        };
        let data = match (rules, observation.data.can_inherit()) {
            (None, true) => State::Unknown(Unknown::ProfileUnestablished),
            (Some(Rules::Iec71Edition2), true) => ln.inherited(),
            _ => State::from((binding.data.reference, Level::Data)),
        };
        let cdc = if observation.cdc.can_inherit() {
            match (rules, data, cdc_name) {
                (None, ..) => State::Unknown(Unknown::ProfileUnestablished),
                (Some(Rules::Iec71Edition2), State::Known(value), Some(name)) => {
                    budget.spend(name.len() + 1)?;
                    match self.bound_definition(
                        value.component,
                        crate::nsd::Kind::Cdc,
                        name,
                        &mut budget,
                    )? {
                        Some(definition) => match definition.identity().component() {
                            Some(component) => State::Known(Value {
                                component,
                                origin: Origin::Definition {
                                    namespace: value.component,
                                    observed_level: match value.origin {
                                        Origin::Observed(level) | Origin::Hierarchy(level) => level,
                                        Origin::Definition { observed_level, .. } => observed_level,
                                    },
                                },
                            }),
                            None => State::Unknown(Unknown::CdcDefinitionUnestablished),
                        },
                        None => State::Unknown(Unknown::CdcDefinitionUnestablished),
                    }
                }
                _ => State::Unknown(Unknown::CdcDefinitionUnestablished),
            }
        } else {
            State::from((binding.cdc.reference, Level::Cdc))
        };
        let result = Assessment {
            ld,
            ln,
            data,
            cdc,
            work_used: budget.work,
            reserved_bytes: budget.bytes - self.reserved_bytes(),
        };
        (budget.checkpoint)()?;
        Ok(result)
    }
}

impl<'original> From<(Reference<'original>, Level)> for State<'original> {
    fn from((reference, observed_level): (Reference<'original>, Level)) -> Self {
        match reference {
            Reference::Matched(component) => Self::Known(Value {
                component,
                origin: Origin::Observed(observed_level),
            }),
            Reference::Unknown(reason) => Self::Unknown(Unknown::Binding(reason)),
            Reference::Conflict(reason) => Self::Conflict(reason),
        }
    }
}

impl State<'_> {
    /// Preserve the source value owner across a child-level hierarchy edge.
    fn inherited(self) -> Self {
        match self {
            Self::Known(value) => Self::Known(Value {
                origin: match value.origin {
                    Origin::Observed(level) | Origin::Hierarchy(level) => Origin::Hierarchy(level),
                    origin @ Origin::Definition { .. } => origin,
                },
                ..value
            }),
            Self::Unknown(_) => Self::Unknown(Unknown::ParentUnestablished),
            Self::Conflict(reason) => Self::Conflict(reason),
        }
    }
}

impl ObservedState<'_> {
    /// Complete absent-field evidence requires a successful FCD read and concrete owner position.
    fn can_inherit(&self) -> bool {
        matches!(self.selection, SelectionEvidence::Concrete)
            && match self.type_evidence {
                TypeEvidence::AttributeAbsent => {
                    matches!(self.read_evidence, ReadEvidence::Success)
                }
                TypeEvidence::FunctionalConstraintAbsent => {
                    matches!(self.read_evidence, ReadEvidence::Unobserved) && self.value.is_none()
                }
                _ => false,
            }
    }
}
