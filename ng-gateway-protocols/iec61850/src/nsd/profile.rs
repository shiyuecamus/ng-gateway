//! Standard definition ownership is independent of declaration and actual namespace agreement.

use super::namespace::effective::State as Effective;
use super::{
    namespace::State,
    qualification::Qualification,
    set::{Limits, NamespaceSet},
    Definition, Document, Error, Kind, NamespaceType, PublicationStage,
};
use crate::{
    engineering::{
        mapping::{
            Input as ReferenceInput, Origin as ReferenceOrigin, Reference, Rules as MappingRules,
            Syntax, Target,
        },
        namespace::coverage::Position,
        BasicType, DeclaredValue, FunctionalConstraint, LogicalDevice, LogicalNode, MmsScalar,
        NodeKind, Server, ValueType,
    },
    mms::data::{AccessResult, Data},
};
use std::mem::size_of;

/// Null/missing hierarchy evidence is independent of a proven absence of GrRef.
enum Parent<'model> {
    Absent,
    Reference(&'model str),
    Unknown,
}

impl<'model> Parent<'model> {
    /// Exact original values never select an active setting group or first duplicate.
    fn declared(
        node: &'model LogicalNode,
        budget: &mut super::set::Budget<'_>,
    ) -> Result<Self, Error> {
        let Some(object) = node.object("GrRef") else {
            return Ok(Self::Absent);
        };
        let Some(field) = object.child("setSrcRef") else {
            return Ok(Self::Unknown);
        };
        budget.spend(1 + object.array_dimensions.len() + field.array_dimensions.len())?;
        if !matches!(&object.kind, NodeKind::DataObject { cdc:Some(cdc), .. } if cdc.as_ref()=="ORG")
            || !matches!(
                field.kind,
                NodeKind::Value(ValueType::Declared(BasicType::ObjectReference))
            )
            || field.functional_constraint != Some(FunctionalConstraint::Sp)
            || !object.array_dimensions.is_empty()
            || !field.array_dimensions.is_empty()
        {
            return Ok(Self::Unknown);
        }
        let indices = &node.instance_value_indices;
        budget.spend(
            (2 + (usize::BITS - indices.len().leading_zeros()) as usize).saturating_mul(520),
        )?;
        let key = [("GrRef", &[][..]), ("setSrcRef", &[][..])];
        let compare = |index: &usize| {
            node.instance_values[*index]
                .path
                .iter()
                .map(|part| (part.name.as_ref(), part.indices.as_slice()))
                .cmp(key)
        };
        let lower = indices.partition_point(|index| compare(index).is_lt());
        let upper = indices.partition_point(|index| !compare(index).is_gt());
        let values = match upper.saturating_sub(lower) {
            0 => field.default_values.as_slice(),
            1 => node.instance_values[indices[lower]].values.as_slice(),
            _ => return Ok(Self::Unknown),
        };
        Self::values(values, budget)
    }

    fn values(
        values: &'model [DeclaredValue],
        budget: &mut super::set::Budget<'_>,
    ) -> Result<Self, Error> {
        budget.spend(1 + values.len())?;
        match values {
            [value] if value.setting_group.is_none() && !value.lexical.is_empty() => {
                budget.spend(value.lexical.len())?;
                Ok(Self::Reference(&value.lexical))
            }
            _ => Ok(Self::Unknown),
        }
    }

    /// Resolve the actual SP wire projection before borrowing its exact captured read value.
    fn observed(
        node: &'model LogicalNode,
        budget: &mut super::set::Budget<'_>,
    ) -> Result<Self, Error> {
        let Some(object) = node.object("GrRef") else {
            return Ok(Self::Absent);
        };
        let Some(field) = object.child("setSrcRef") else {
            return Ok(Self::Unknown);
        };
        budget.spend(
            1 + object.array_dimensions.len()
                + field.array_dimensions.len()
                + object.projections.len()
                + object.observed_reads.len(),
        )?;
        if !object.array_dimensions.is_empty()
            || !field.array_dimensions.is_empty()
            || !matches!(
                field.kind,
                NodeKind::Value(ValueType::Observed(MmsScalar::VisibleString(-129)))
            )
        {
            return Ok(Self::Unknown);
        }
        let Some(projection) = object
            .projections
            .iter()
            .find(|projection| projection.functional_constraint == FunctionalConstraint::Sp)
        else {
            return Ok(Self::Unknown);
        };
        budget.spend(1 + projection.child_order.len())?;
        let Some(position) = projection
            .child_order
            .iter()
            .position(|index| std::ptr::eq(&object.children[*index], field))
        else {
            return Ok(Self::Unknown);
        };
        let Some(read) = object
            .observed_reads
            .iter()
            .find(|read| read.functional_constraint == FunctionalConstraint::Sp)
        else {
            return Ok(Self::Unknown);
        };
        match &read.result {
            AccessResult::Success(Data::Structure(values)) => match values.get(position) {
                Some(Data::VisibleString(value)) if !value.is_empty() => {
                    budget.spend(value.len())?;
                    Ok(Self::Reference(value))
                }
                _ => Ok(Self::Unknown),
            },
            _ => Ok(Self::Unknown),
        }
    }

    /// SCL may use @ldInst; an online reference must already be the exact absolute LD name.
    fn target(
        self,
        server: &'model Server,
        origin: ReferenceOrigin,
        budget: &mut super::set::Budget<'_>,
    ) -> Result<Option<&'model LogicalDevice>, Error> {
        let Self::Reference(value) = self else {
            return Ok(None);
        };
        budget.spend(1 + value.len())?;
        let reference = Reference::try_from(ReferenceInput {
            rules: MappingRules::Iec81Edition2,
            syntax: Syntax::Acsi,
            origin,
            value,
        })
        .map_err(|_| Error::Reference {
            offset: 0,
            reason: "GrRef has invalid reference syntax or source origin",
        })?;
        let (name, instance) = match reference.target() {
            Target::Acsi {
                domain,
                logical_node: None,
                ..
            } => (domain, false),
            Target::IedRelative {
                instance,
                logical_node: None,
                ..
            } => (instance, true),
            _ => {
                return Err(Error::Reference {
                    offset: 0,
                    reason: "GrRef must reference an exact LD, not an LN or object path",
                })
            }
        };
        if instance {
            let mut target = None;
            for device in &server.logical_devices {
                budget.spend(
                    1 + device
                        .declared_instance
                        .as_ref()
                        .map_or(0, |name| name.len()),
                )?;
                if device.declared_instance.as_deref() == Some(name)
                    && target.replace(device).is_some()
                {
                    return Err(Error::Duplicate { offset: 0 });
                }
            }
            target
                .ok_or(Error::Reference {
                    offset: 0,
                    reason: "declared GrRef points outside its IED server",
                })
                .map(Some)
        } else {
            budget.spend(name.len().saturating_mul(
                1 + (usize::BITS - server.logical_devices.len().leading_zeros()) as usize,
            ))?;
            Ok(server.device(name))
        }
    }
}

/// Explicit cited support remains documentary evidence, never a runtime permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    /// The original claims support for this exact object scope.
    Supported,
    /// The original claims no support for this exact object scope.
    Unsupported,
}

/// A borrowed exact DO/SDO path cannot turn a local name into a path alias.
pub struct Object<'query> {
    /// Exact captured domain.
    pub domain: &'query str,
    /// Exact LN instance.
    pub logical_node: &'query str,
    /// Complete original object path and explicit indices.
    pub path: Box<[crate::engineering::PathComponent]>,
}

/// A caller supplies a cited PICS statement; complete model evidence is still assessed internally.
pub struct Substitution<'query> {
    /// Explicit scoped assertion in the immutable PICS original.
    pub support: Support,
    /// Digest of the independently verified supporting original.
    pub source: [u8; 32],
    /// Exact bounded original clause/page/table locator.
    pub locator: &'query str,
    /// Only these explicit object scopes are covered.
    pub objects: Box<[Object<'query>]>,
}

/// A complete modelling operation may assess documentary claims against actual immutable evidence.
#[derive(Clone, Copy)]
pub struct Context<'model, 'query> {
    /// Explicit captured-domain mapping applicability; namespace coordinates never supply it.
    pub mapping: Option<crate::engineering::mapping::Rules>,
    /// Complete declared IED server owns relative-instance reference resolution.
    pub declaration_server: &'model crate::engineering::Server,
    /// Same-generation actual server owns absolute LD target and hierarchy evidence.
    pub observation_server: &'model crate::engineering::Server,
    /// Same-generation complete observed LD, including its internally compiled directory witness.
    pub observation: &'model crate::engineering::LogicalDevice,
    /// Original-backed declarations; empty means unknown, not Unsupported.
    pub substitution: &'query [Substitution<'query>],
}

impl Context<'_, '_> {
    /// Join exact declared and captured parent chains before establishing root presence.
    /// Missing reads/targets stay unknown; lexical contradictions and loops deny the complete proof.
    pub(super) fn root_logical_device(
        self,
        logical_node: &LogicalNode,
        budget: &mut super::set::Budget<'_>,
    ) -> Result<super::presence::Fact, Error> {
        budget.spend(1 + logical_node.name.len())?;
        if logical_node.declared_class.as_deref() != Some("LLN0")
            || logical_node.name.as_ref() != "LLN0"
        {
            return Ok(super::presence::Fact::Unknown);
        }
        let Some(mut current) = self.declaration_server.device(&self.observation.domain) else {
            return Ok(super::presence::Fact::Unknown);
        };
        let mut visited = Vec::new();
        loop {
            if visited.len() >= budget.limits.max_depth {
                return Err(Error::Capacity {
                    resource: "logical-device hierarchy depth",
                    limit: budget.limits.max_depth,
                });
            }
            budget.spend(1 + visited.len())?;
            if visited
                .iter()
                .any(|previous| std::ptr::eq(*previous, current))
            {
                return Err(Error::Reference {
                    offset: 0,
                    reason: "GrRef logical-device hierarchy contains a loop",
                });
            }
            budget.push(&mut visited, current)?;
            budget.spend(
                1 + current.domain.len().saturating_mul(
                    1 + (usize::BITS
                        - self
                            .observation_server
                            .logical_devices
                            .len()
                            .leading_zeros()) as usize,
                ),
            )?;
            let Some(actual) = self.observation_server.device(&current.domain) else {
                return Ok(super::presence::Fact::Unknown);
            };
            if actual.observed_directory.is_none() {
                return Ok(super::presence::Fact::Unknown);
            }
            budget.spend(
                2 + (usize::BITS - current.logical_nodes.len().leading_zeros()) as usize
                    + (usize::BITS - actual.logical_nodes.len().leading_zeros()) as usize,
            )?;
            let (Some(declared), Some(observed)) = (current.node("LLN0"), actual.node("LLN0"))
            else {
                return Ok(super::presence::Fact::Unknown);
            };
            match (
                Parent::declared(declared, budget)?,
                Parent::observed(observed, budget)?,
            ) {
                (Parent::Absent, Parent::Absent) => {
                    return Ok(if visited.len() == 1 {
                        super::presence::Fact::True
                    } else {
                        super::presence::Fact::False
                    })
                }
                (declared @ Parent::Reference(_), observed @ Parent::Reference(_)) => {
                    let declared = declared
                        .target(
                            self.declaration_server,
                            ReferenceOrigin::Declaration,
                            budget,
                        )?
                        .ok_or(Error::Reference {
                            offset: 0,
                            reason: "declared GrRef has no matching logical device",
                        })?;
                    let Some(observed) = observed.target(
                        self.observation_server,
                        ReferenceOrigin::Observation,
                        budget,
                    )?
                    else {
                        return Ok(super::presence::Fact::Unknown);
                    };
                    budget.spend(1 + declared.domain.len() + observed.domain.len())?;
                    if declared.domain != observed.domain {
                        return Err(Error::Reference {
                            offset: 0,
                            reason: "declared and captured GrRef parent logical devices conflict",
                        });
                    }
                    current = declared;
                }
                _ => return Ok(super::presence::Fact::Unknown),
            }
        }
    }

    /// Every cited scope must resolve in the complete declared device before any predicate is used.
    pub(super) fn validate(
        self,
        device: &crate::engineering::LogicalDevice,
        budget: &mut super::set::Budget<'_>,
    ) -> Result<(), Error> {
        if self.observation.domain != device.domain {
            return Err(Error::Reference {
                offset: 0,
                reason: "PICS actual evidence belongs to a different declared device",
            });
        }
        budget.spend(
            1 + device.domain.len().saturating_mul(
                2 + (usize::BITS
                    - self
                        .declaration_server
                        .logical_devices
                        .len()
                        .leading_zeros()) as usize
                    + (usize::BITS
                        - self
                            .observation_server
                            .logical_devices
                            .len()
                            .leading_zeros()) as usize,
            ),
        )?;
        if !self
            .declaration_server
            .device(&device.domain)
            .is_some_and(|actual| std::ptr::eq(actual, device))
            || !self
                .observation_server
                .device(&device.domain)
                .is_some_and(|actual| std::ptr::eq(actual, self.observation))
        {
            return Err(Error::Reference {
                offset: 0,
                reason: "profile device does not belong to its exact declared/observed server",
            });
        }
        let mut claimed_objects = Vec::new();
        for claim in self.substitution {
            budget.spend(1 + claim.locator.len())?;
            if claim.locator.is_empty() || claim.locator.len() > 256 || claim.objects.is_empty() {
                return Err(Error::Reference {
                    offset: 0,
                    reason: "PICS statement has no bounded original locator/object scopes",
                });
            }
            for object in &claim.objects {
                budget.spend(
                    1 + object.domain.len() + object.logical_node.len() + object.path.len(),
                )?;
                if object.domain != device.domain.as_ref()
                    || object.path.is_empty()
                    || object.path.len() > budget.limits.max_depth
                {
                    return Err(Error::Reference {
                        offset: 0,
                        reason: "PICS statement has a foreign or empty object scope",
                    });
                }
                let node = device.node(object.logical_node).ok_or(Error::Reference {
                    offset: 0,
                    reason: "PICS object LN is absent from the complete declaration",
                })?;
                let mut selected = None;
                for part in &object.path {
                    budget.spend(1 + part.name.len() + part.indices.len())?;
                    let next = match selected {
                        None => node.object(&part.name),
                        Some(parent) => crate::engineering::DataNode::child(parent, &part.name),
                    }
                    .ok_or(Error::Reference {
                        offset: 0,
                        reason: "PICS object path is absent from the complete declaration",
                    })?;
                    if !matches!(next.kind, crate::engineering::NodeKind::DataObject { .. }) {
                        return Err(Error::Reference {
                            offset: 0,
                            reason:
                                "PICS object scope selects a data attribute instead of a DO/SDO",
                        });
                    }
                    if !part.indices.is_empty()
                        && (part.indices.len() != next.array_dimensions.len()
                            || part.indices.iter().zip(&next.array_dimensions).any(
                                |(index, axis)| axis.count.is_none_or(|count| *index >= count),
                            ))
                    {
                        return Err(Error::Reference { offset: 0, reason: "PICS array scope is incomplete, unbounded or outside its exact dimensions" });
                    }
                    selected = Some(next);
                }
                for previous in &claimed_objects {
                    budget.spend(1 + object.logical_node.len() + object.path.len())?;
                    let previous: &&Object<'_> = previous;
                    let overlapping = previous.logical_node == object.logical_node
                        && previous.path.len() == object.path.len()
                        && previous.path.iter().zip(&object.path).all(|(left, right)| {
                            left.name == right.name
                                && (left.indices.is_empty()
                                    || right.indices.is_empty()
                                    || left.indices == right.indices)
                        });
                    if overlapping {
                        return Err(Error::Duplicate { offset: 0 });
                    }
                }
                budget.push(&mut claimed_objects, object)?;
            }
        }
        (budget.checkpoint)()?;
        Ok(())
    }
}

/// Object-level PICS support remains independent of complete attribute presence and actual types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubstitutionEvidence {
    /// No cited scope or no complete actual-directory/path evidence was available.
    Unknown,
    /// Exact cited support declaration assessed against the same captured object scope.
    Declared {
        /// Support claim, never actual service execution permission.
        support: Support,
        /// Exact original digest retaining the claim.
        source: [u8; 32],
        /// Actual SV FC projection exists in the closed captured object directory/type graph.
        observed_sv: bool,
    },
}

/// The exact control-model ordinal is assessed independently of presence and service execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlModel {
    /// Status-only objects permit no control service sequence.
    StatusOnly,
    /// Direct operation with normal security semantics.
    DirectNormal,
    /// Select-before-operate with normal security semantics.
    SelectNormal,
    /// Direct operation with enhanced command termination semantics.
    DirectEnhanced,
    /// Select-before-operate with enhanced command termination semantics.
    SelectEnhanced,
}

impl TryFrom<u8> for ControlModel {
    type Error = Error;
    fn try_from(value: u8) -> Result<Self, Error> {
        match value {
            0 => Ok(Self::StatusOnly),
            1 => Ok(Self::DirectNormal),
            2 => Ok(Self::SelectNormal),
            3 => Ok(Self::DirectEnhanced),
            4 => Ok(Self::SelectEnhanced),
            _ => Err(Error::Reference {
                offset: 0,
                reason: "ctlModel ordinal lies outside original enumeration",
            }),
        }
    }
}
impl std::fmt::Display for ControlModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::StatusOnly => "status-only",
            Self::DirectNormal => "direct-with-normal-security",
            Self::SelectNormal => "sbo-with-normal-security",
            Self::DirectEnhanced => "direct-with-enhanced-security",
            Self::SelectEnhanced => "sbo-with-enhanced-security",
        })
    }
}

/// Declared and observed control values retain their independently established evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlModelEvidence {
    /// The complete original CDC has no ctlModel member.
    NotApplicable,
    /// Original type, scope or declared value is not established.
    Unknown,
    /// One original-backed declaration retains independent same-generation observation.
    Declared {
        /// Exact semantic ordinal under the original CtlModelKind enumeration.
        declared: ControlModel,
        /// Captured CF value state; declaration defaults never supply a read.
        observation: ControlModelObservation,
    },
}

/// Captured control-model states never default from missing data or transport failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlModelObservation {
    /// No closed actual object/type/read witness exists for this exact scope.
    Unestablished,
    /// Exact CF read exists and its remote failure remains evidence.
    ReadFailure,
    /// Complete exact primitive type and integer ordinal were captured.
    Value(ControlModel),
    /// Captured primitive type or ordinal contradicts the control-model contract.
    Invalid,
}

impl ControlModelEvidence {
    /// Only established value/type contradictions deny this independent profile relationship.
    pub fn conflict(self) -> bool {
        matches!(
            self,
            Self::Declared {
                observation: ControlModelObservation::Invalid,
                ..
            }
        ) || matches!(self, Self::Declared { declared, observation: ControlModelObservation::Value(observed) } if declared!=observed)
    }
    /// A complete runtime profile needs a captured value; declaration-only assessment is separate.
    pub fn unresolved(self) -> bool {
        matches!(
            self,
            Self::Unknown
                | Self::Declared {
                    observation: ControlModelObservation::Unestablished
                        | ControlModelObservation::ReadFailure,
                    ..
                }
        )
    }
}

/// Explicit part applicability carries no inferred device-wide edition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edition {
    /// Original edition 2.0, without the amendment.
    Two,
    /// Edition 2.1, including its independently declared amendment.
    TwoAmended,
}

/// Immutable originals are independently selected for every modelling part.
pub struct Originals<'original> {
    /// Part 7-2 owns primitive, FC and presence definitions.
    pub acsi: &'original Document,
    /// Part 7-3 alone owns standardized CDC definitions.
    pub data_classes: &'original Document,
    /// Part 7-4 owns standardized LN definitions and extension ancestry.
    pub logical_nodes: &'original Document,
    /// Explicit publication applicability, separate from namespace coordinates.
    pub editions: [Edition; 3],
}

/// Precise immutable witnesses distinguish private definitions from missing evidence.
#[derive(Clone, Copy)]
pub enum Conflict<'original> {
    /// A complete CDC tree was supplied by an original other than selected part 7-3.
    CdcOwner(Definition<'original>),
    /// An effective CDC namespace contradicts the selected standardized owner.
    CdcNamespace(Definition<'original>),
    /// Complete observed effective CDC namespace contradicts selected part 7-3.
    ObservedCdcNamespace(&'original super::ComponentIdentity),
}

/// Owner closure is one assessed slice, not service/security/runtime certification.
pub struct Assessment<'original> {
    conflicts: Vec<Conflict<'original>>,
    /// Legal private LN extensions need separately pinned MICS/TICS and original ancestry evidence.
    extensions: Vec<Definition<'original>>,
    qualification_conflict: bool,
    unresolved: bool,
    work_used: usize,
    reserved_bytes: usize,
}

impl<'original> Assessment<'original> {
    /// Every original conflict remains available to host diagnostics.
    pub fn conflicts(&self) -> &[Conflict<'original>] {
        &self.conflicts
    }

    /// Unqualified private LN witnesses are not automatically standard violations.
    pub fn extensions(&self) -> &[Definition<'original>] {
        &self.extensions
    }

    /// Missing qualification remains distinct from a known conflict.
    pub fn unresolved(&self) -> bool {
        self.unresolved
    }

    /// Complete owners do not grant another profile dimension.
    pub fn complete(&self) -> bool {
        !self.conflict() && !self.unresolved
    }

    /// Independent actual/declaration conflict and definition-owner conflict both deny closure.
    pub fn conflict(&self) -> bool {
        self.qualification_conflict || !self.conflicts.is_empty()
    }

    /// Work consumed beyond earlier qualification stages.
    pub fn work_used(&self) -> usize {
        self.work_used
    }

    /// Reservation includes the original set and result growth scratch.
    pub fn reserved_bytes(&self) -> usize {
        self.reserved_bytes
    }
}

impl<'original> NamespaceSet<'original> {
    /// Join every complete LN, nested CDC and effective scope with exact standard owners.
    /// Private LN extensions need a separate governed extension contract and remain unqualified.
    pub fn assess_standard_owners(
        &self,
        qualification: &Qualification<'_, 'original>,
        originals: Originals<'original>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Assessment<'original>, Error> {
        let mut budget = self.assessment_budget(limits, checkpoint)?;
        budget.spend(qualification.original_count().saturating_mul(2))?;
        if !qualification.belongs_to(self) {
            return Err(Error::Reference {
                offset: 0,
                reason: "standard owner qualification belongs to a different original set",
            });
        }
        budget.charge(size_of::<Assessment<'original>>())?;
        for ((original, name), edition) in [
            (originals.acsi, "IEC 61850-7-2"),
            (originals.data_classes, "IEC 61850-7-3"),
            (originals.logical_nodes, "IEC 61850-7-4"),
        ]
        .into_iter()
        .zip(originals.editions)
        {
            budget.spend(name.len() + 1)?;
            budget.spend(qualification.original_count())?;
            let identity = original.identity().data().ok_or(Error::Reference {
                offset: original.root().offset(),
                reason: "standard modelling original is not a data namespace",
            })?;
            if identity.component.namespace.id.as_ref() != name
                || identity.component.publication_stage != PublicationStage::Is
                || identity
                    .purpose
                    .is_some_and(|purpose| purpose != NamespaceType::Basic)
                || !self.owns_component(&identity.component)
            {
                return Err(Error::Reference {
                    offset: original.root().offset(),
                    reason: "standard modelling original is foreign, private or not published",
                });
            }
            // Explicit applicability must agree with the original, never originate from it.
            if identity.component.namespace.version != 2007
                || identity.component.namespace.revision
                    != match edition {
                        Edition::Two => 'A',
                        Edition::TwoAmended => 'B',
                    }
            {
                return Err(Error::Reference {
                    offset: original.root().offset(),
                    reason: "explicit part edition contradicts selected standard original",
                });
            }
        }
        let mut conflicts = Vec::new();
        let mut extensions = Vec::new();
        let mut unresolved = qualification.unresolved();
        for node in &qualification.declaration().logical_nodes {
            budget.spend(1)?;
            match node.original {
                Some(original) if !original.owned_by(originals.logical_nodes) => {
                    budget.push(&mut extensions, original)?;
                    unresolved = true;
                }
                None => unresolved = true,
                _ => {}
            }
            for object in &node.objects {
                budget.spend(1)?;
                if let Some(data) = &object.data {
                    for container in &data.containers {
                        budget.spend(1)?;
                        if !container.original.owned_by(originals.data_classes) {
                            budget.push(&mut conflicts, Conflict::CdcOwner(container.original))?;
                        }
                    }
                } else {
                    unresolved = true;
                }
                for scope in &object.scopes {
                    budget.spend(1)?;
                    if matches!(
                        scope.position,
                        Position::Template {
                            remaining_instances: Some(0)
                        }
                    ) {
                        continue;
                    }
                    let Some(definition) = scope.namespaces.cdc_definition else {
                        unresolved = true;
                        continue;
                    };
                    if !definition.owned_by(originals.data_classes) {
                        budget.push(&mut conflicts, Conflict::CdcOwner(definition))?;
                    }
                    let expected = originals.data_classes.identity().component();
                    let actual = match scope.namespaces.cdc {
                        State::Matched { component, .. } => Some(component),
                        State::Definition(definition) => definition.component(),
                        State::Unknown { .. } => None,
                    };
                    match (actual, expected) {
                        (Some(actual), Some(expected)) if !std::ptr::eq(actual, expected) => {
                            budget.push(&mut conflicts, Conflict::CdcNamespace(definition))?;
                        }
                        (None, _) | (_, None) => unresolved = true,
                        _ => {}
                    }
                    if definition.kind() != Kind::Cdc {
                        return Err(Error::Reference {
                            offset: definition.offset(),
                            reason: "standard CDC witness has a different category",
                        });
                    }
                }
            }
        }
        for scope in qualification.observations() {
            budget.spend(1)?;
            match scope.cdc {
                Effective::Known(value) => {
                    if !originals
                        .data_classes
                        .identity()
                        .component()
                        .is_some_and(|expected| std::ptr::eq(value.component, expected))
                    {
                        budget.push(
                            &mut conflicts,
                            Conflict::ObservedCdcNamespace(value.component),
                        )?;
                    }
                }
                Effective::Unknown(_) => unresolved = true,
                Effective::Conflict(_) => {}
            }
            // Exact actual LN class resolution is already retained by the namespace comparison;
            // require its effective original owner to agree with the selected standard LN original.
            match scope.ln {
                Effective::Known(value) => {
                    let node = &qualification.declaration().logical_nodes[scope.logical_node];
                    if let Some(original) = node.original {
                        let name = original.attribute("name").ok_or(Error::Reference {
                            offset: original.offset(),
                            reason: "qualified LN definition has no name",
                        })?;
                        match self.bound_definition(
                            value.component,
                            Kind::LnClass,
                            name,
                            &mut budget,
                        )? {
                            Some(actual) if !actual.owned_by(originals.logical_nodes) => {
                                budget.push(&mut extensions, actual)?;
                                unresolved = true;
                            }
                            None => unresolved = true,
                            _ => {}
                        }
                    } else {
                        unresolved = true;
                    }
                }
                Effective::Unknown(_) => unresolved = true,
                Effective::Conflict(_) => {}
            }
        }
        (budget.checkpoint)()?;
        Ok(Assessment {
            conflicts,
            extensions,
            qualification_conflict: qualification.conflict(),
            unresolved,
            work_used: budget.work,
            reserved_bytes: budget.bytes,
        })
    }
}
