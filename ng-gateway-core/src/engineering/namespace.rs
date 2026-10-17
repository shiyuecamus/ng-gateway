//! Host preflight joins admitted original provenance with complete protocol-native declaration evidence.

use super::{
    goose::{NamespaceOriginal, RelationshipEvidence},
    input::NamespaceFacts,
    view::PageBudget,
};
use ng_engineering_iec61850::Documentary;
use ng_gateway_error::engineering::EngineeringError;
use ng_gateway_models::{
    domain::{
        engineering::AssetSource,
        engineering_goose::{
            NamespaceAttributeDeclaration, NamespaceComparisonUnknown, NamespaceControlModel,
            NamespaceControlModelObservation, NamespaceDeclarations, NamespaceDeclaredValue,
            NamespaceEffectiveOrigin, NamespaceEffectiveState, NamespaceEffectiveUnknown,
            NamespaceEvidence, NamespaceLevel, NamespaceLogicalNode, NamespaceObject,
            NamespaceObservations, NamespaceObservedComparison, NamespaceObservedConflict,
            NamespaceObservedReference, NamespaceObservedState, NamespaceObservedUnknown,
            NamespaceOrigin, NamespacePathPart, NamespacePosition, NamespacePresence,
            NamespacePresenceViolation, NamespaceProfileApplicability, NamespaceReadEvidence,
            NamespaceReadValue, NamespaceResolution, NamespaceScope, NamespaceSelectionEvidence,
            NamespaceState, NamespaceSubstitution, NamespaceTypeEvidence, NamespaceUnknown,
            NamespaceValue, SourceTypeScope,
        },
        ied_contract::CapturedDeclarations,
    },
    settings::EngineeringSettings,
};
use ng_gateway_sdk::engineering::declarations::{Edition, StandardPart};
use ng_gateway_sdk::engineering::namespaces::{
    MappingPrimitive, NamespaceBasis, NamespaceRules, PresenceRules,
};
use ng_proto_iec61850::{
    engineering::{
        namespace::{
            coverage::{Coverage, Limits as NamespaceLimits, Position, Selection},
            observation::{
                Evidence as ObservedEvidence, ReadEvidence, SelectionEvidence,
                State as ObservedState, TypeEvidence,
            },
            Attribute, Origin, Resolution,
        },
        PathComponent, Server,
    },
    error::ProtocolError,
    mms::data::{BinaryTime, Data, FloatingPoint},
    nsd::{
        namespace::{
            effective::{
                Origin as NativeEffectiveOrigin, State as NativeEffectiveState,
                Unknown as NativeEffectiveUnknown,
            },
            observed::{
                Comparison as NativeComparison, ComparisonUnknown as NativeComparisonUnknown,
                Conflict as NativeObservedConflict, Field as NativeField,
                Reference as NativeReference, Unknown as NativeObservedUnknown,
            },
            Rules, State as NativeState, Unknown as NativeUnknown, Value as NativeValue,
        },
        presence::{Assessment as PresenceAssessment, RuleSet, Violation as PresenceViolation},
        set::{Limits, MappingPrimitive as NativePrimitive, NamespaceSet, ServiceBinding},
        Role,
    },
};
use std::mem::size_of;

/// The real protocol-to-host enum boundary preserves every established conflict cause.
struct ConflictEvidence(NativeObservedConflict);

/// Context-free protocol level conversion has one host boundary owner.
struct LevelEvidence(ng_proto_iec61850::nsd::namespace::Level);

impl From<LevelEvidence> for NamespaceLevel {
    fn from(value: LevelEvidence) -> Self {
        match value.0 {
            ng_proto_iec61850::nsd::namespace::Level::LogicalDevice => Self::LogicalDevice,
            ng_proto_iec61850::nsd::namespace::Level::LogicalNode => Self::LogicalNode,
            ng_proto_iec61850::nsd::namespace::Level::Data => Self::Data,
            ng_proto_iec61850::nsd::namespace::Level::Cdc => Self::Cdc,
        }
    }
}

impl From<ConflictEvidence> for NamespaceObservedConflict {
    fn from(value: ConflictEvidence) -> Self {
        match value.0 {
            NativeObservedConflict::PrimitiveRepresentation => Self::PrimitiveRepresentation,
            NativeObservedConflict::AttributeArray => Self::AttributeArray,
            NativeObservedConflict::SelectionInvalid => Self::SelectionInvalid,
            NativeObservedConflict::ValueRepresentation => Self::ValueRepresentation,
            NativeObservedConflict::NamespaceSyntax => Self::NamespaceSyntax,
            NativeObservedConflict::OriginalPurpose => Self::OriginalPurpose,
        }
    }
}

/// One host-owned model and its exact original basis; no registry/global default is queried here.
pub(super) struct Input<'a> {
    pub captured_declarations: &'a CapturedDeclarations,
    pub declaration: &'a Server,
    pub observation: &'a Server,
    pub domain: &'a str,
    pub basis: &'a NamespaceBasis,
    pub originals: &'a [NamespaceOriginal<'a>],
    pub prior_work: usize,
    pub prior_type_bytes: usize,
}

/// Existing source construction policy owns bounded graph work, scratch and response bytes.
pub(super) struct Planner<'a> {
    settings: &'a EngineeringSettings,
}

impl<'a> Planner<'a> {
    /// Use actual host startup limits; a selected original cannot request larger quotas.
    pub fn new(settings: &'a EngineeringSettings) -> Self {
        Self { settings }
    }

    /// Resolve exact pinned originals and complete every actual LN, retaining source-bound unknowns.
    pub fn compile(
        &self,
        input: Input<'_>,
        output: &mut PageBudget,
        checkpoint: &mut dyn FnMut() -> Result<(), ProtocolError>,
    ) -> Result<NamespaceEvidence, EngineeringError> {
        checkpoint().map_err(protocol_error)?;
        let profile_applicability = match input.captured_declarations {
            CapturedDeclarations::Unrecorded {} => NamespaceProfileApplicability::Unrecorded,
            CapturedDeclarations::Published { snapshot }
                if !snapshot
                    .contract
                    .domains
                    .iter()
                    .any(|domain| domain == input.domain) =>
            {
                NamespaceProfileApplicability::DomainNotDeclared
            }
            CapturedDeclarations::Published { snapshot } => {
                match snapshot
                    .contract
                    .parts
                    .iter()
                    .find(|part| part.part == StandardPart::Semantics71)
                {
                    None => NamespaceProfileApplicability::PartNotDeclared,
                    Some(part) => match (input.basis.rules, part.edition) {
                        (
                            NamespaceRules::Iec71Edition2,
                            Edition {
                                major: 2,
                                amendment: 0,
                            },
                        ) => NamespaceProfileApplicability::DeclaredForRules {
                            edition: part.edition,
                        },
                        _ => NamespaceProfileApplicability::UnqualifiedEdition {
                            edition: part.edition,
                        },
                    },
                }
            }
        };
        let presence_applicability = match input.captured_declarations {
            CapturedDeclarations::Unrecorded {} => NamespaceProfileApplicability::Unrecorded,
            CapturedDeclarations::Published { snapshot }
                if !snapshot
                    .contract
                    .domains
                    .iter()
                    .any(|domain| domain == input.domain) =>
            {
                NamespaceProfileApplicability::DomainNotDeclared
            }
            CapturedDeclarations::Published { snapshot } => {
                match snapshot
                    .contract
                    .parts
                    .iter()
                    .find(|part| part.part == StandardPart::Acsi72)
                {
                    None => NamespaceProfileApplicability::PartNotDeclared,
                    Some(part) => {
                        let amendment = match input.basis.presence_rules {
                            PresenceRules::Tr9010Edition1 => 0,
                            PresenceRules::Iec71Amendment2020 => 1,
                        };
                        if part.edition
                            == (Edition {
                                major: 2,
                                amendment,
                            })
                        {
                            NamespaceProfileApplicability::DeclaredForRules {
                                edition: part.edition,
                            }
                        } else {
                            NamespaceProfileApplicability::UnqualifiedEdition {
                                edition: part.edition,
                            }
                        }
                    }
                }
            }
        };
        output.charge(size_of::<NamespaceEvidence>())?;
        let mut original_infos = Vec::new();
        for original in input.originals {
            checkpoint().map_err(protocol_error)?;
            original.info.source.validate()?;
            if !matches!(&original.info.source, AssetSource::Nsd { schema, identity, .. }
            if schema == original.model.format().identifier()
                && *identity == ng_gateway_sdk::engineering::NsdIdentity::from(
                    NamespaceFacts(original.model.identity())
                ))
            {
                return Err(EngineeringError::Integrity(
                    "namespace original identity/provenance mismatch",
                ));
            }
            output.charge(
                size_of::<ng_gateway_models::domain::engineering::AssetInfo>()
                    + original.info.imported_by.len()
                    + 512,
            )?;
            original_infos
                .try_reserve(1)
                .map_err(|_| EngineeringError::Capacity("namespace original output"))?;
            original_infos.push(original.info.clone());
        }
        let find = |digest| {
            input
                .originals
                .iter()
                .find(|original| original.info.digest == digest)
                .ok_or(EngineeringError::Integrity(
                    "selected namespace original owner is absent",
                ))
        };
        let mut data = Vec::new();
        output.charge(
            input
                .basis
                .data
                .len()
                .saturating_mul(size_of::<&ng_proto_iec61850::nsd::Document>()),
        )?;
        for digest in &input.basis.data {
            let original = find(*digest)?;
            if original.model.identity().role() != Role::Data {
                return Err(EngineeringError::Integrity(
                    "selected namespace data role differs",
                ));
            }
            data.try_reserve(1)
                .map_err(|_| EngineeringError::Capacity("namespace data source references"))?;
            data.push(original.model);
        }
        output.charge(input.basis.services.len().saturating_mul(
            size_of::<Vec<NativePrimitive>>()
                + size_of::<ServiceBinding<'_>>()
                + 2 * size_of::<NativePrimitive>(),
        ))?;
        let mut primitives = Vec::new();
        primitives
            .try_reserve_exact(input.basis.services.len())
            .map_err(|_| EngineeringError::Capacity("namespace mapping primitive groups"))?;
        for binding in &input.basis.services {
            let mut values = Vec::new();
            values
                .try_reserve_exact(binding.primitives.len())
                .map_err(|_| EngineeringError::Capacity("namespace mapping primitives"))?;
            for value in &binding.primitives {
                values.push(match value {
                    MappingPrimitive::Octet6 => NativePrimitive::Octet6,
                    MappingPrimitive::Octet16 => NativePrimitive::Octet16,
                });
            }
            primitives.push(values);
        }
        let mut services = Vec::new();
        for (index, binding) in input.basis.services.iter().enumerate() {
            services
                .try_reserve(1)
                .map_err(|_| EngineeringError::Capacity("namespace service references"))?;
            services.push(ServiceBinding {
                service: find(binding.service)?.model,
                applicability: find(binding.applicability)?.model,
                data: find(binding.data)?.model.identity().component().ok_or(
                    EngineeringError::Integrity("namespace data component is absent"),
                )?,
                primitives: &primitives[index],
            });
        }
        let limits = Limits {
            max_bytes: self
                .settings
                .max_source_bytes
                .checked_sub(input.prior_type_bytes)
                .filter(|remaining| *remaining > 0)
                .ok_or(EngineeringError::Capacity(
                    "joined GOOSE/namespace type bytes",
                ))?,
            max_work: self
                .settings
                .max_source_work
                .checked_sub(input.prior_work)
                .filter(|remaining| *remaining > 0)
                .ok_or(EngineeringError::Capacity("joined GOOSE/namespace work"))?,
            ..Limits::default()
        };
        let mut termination = None;
        let set_result = NamespaceSet::resolve(data, services, limits, &mut || {
            checkpoint().map_err(|error| {
                termination = Some(protocol_error(error));
                ng_proto_iec61850::nsd::Error::Cancelled
            })
        });
        let set = set_result
            .map_err(|error| termination.take().unwrap_or_else(|| namespace_error(error)))?;
        let mut remaining_work = limits
            .max_work
            .checked_sub(set.construction_work())
            .ok_or(EngineeringError::Capacity("whole namespace graph work"))?;
        let mut documentary_termination = None;
        let documentary = match input.captured_declarations {
            CapturedDeclarations::Published { snapshot }
                if snapshot
                    .contract
                    .domains
                    .iter()
                    .any(|domain| domain == input.domain) =>
            {
                Some(
                    Documentary::compile(
                        &snapshot.contract,
                        input.domain,
                        limits.max_bytes,
                        remaining_work,
                        &mut || {
                            checkpoint().map_err(|error| {
                                documentary_termination = Some(protocol_error(error));
                                ng_gateway_sdk::error::DriverError::ValidationError(
                                    "documentary caller authority expired".into(),
                                )
                            })
                        },
                    )
                    .map_err(|error| {
                        documentary_termination
                            .take()
                            .unwrap_or_else(|| match error {
                                ng_gateway_sdk::error::DriverError::ResourceExhausted {
                                    ..
                                } => EngineeringError::Capacity("documentary source conversion"),
                                error => EngineeringError::InvalidInput(error.to_string()),
                            })
                    })?,
                )
            }
            CapturedDeclarations::Unrecorded {} | CapturedDeclarations::Published { .. } => None,
        };
        if let Some(documentary) = &documentary {
            remaining_work = remaining_work
                .checked_sub(documentary.work_used())
                .ok_or(EngineeringError::Capacity("PICS source conversion work"))?;
            output.charge(documentary.reserved_bytes())?;
        }
        let domain = input
            .declaration
            .device(input.domain)
            .ok_or(EngineeringError::Integrity(
                "namespace source domain is absent",
            ))?;
        let mut remaining_coverage_bytes =
            limits.max_bytes.checked_sub(set.reserved_bytes()).ok_or(
                EngineeringError::Capacity("joined namespace coverage bytes"),
            )?;
        let mut coverage_bytes = 0usize;
        let mut inputs = Vec::new();
        for node in &domain.logical_nodes {
            output.charge(size_of::<Vec<Coverage<'_>>>())?;
            let mut declarations = Vec::new();
            for object in &node.objects {
                if !object.array_dimensions.is_empty() {
                    return Err(EngineeringError::InvalidInput(
                        "SCL top-level DO cannot be an array".into(),
                    ));
                }
                let mut additional = Vec::new();
                if let Some(documentary) = &documentary {
                    for claim in documentary.substitution() {
                        for scope in &claim.objects {
                            checkpoint().map_err(protocol_error)?;
                            remaining_work = remaining_work
                                .checked_sub(1 + scope.logical_node.len() + scope.path.len())
                                .ok_or(EngineeringError::Capacity(
                                    "PICS additional namespace scope work",
                                ))?;
                            if scope.logical_node == node.name.as_ref()
                                && scope
                                    .path
                                    .first()
                                    .is_some_and(|part| part.name.as_ref() == object.name.as_ref())
                                && scope.path.iter().any(|part| !part.indices.is_empty())
                            {
                                output.charge(size_of::<&[PathComponent]>() * 2)?;
                                additional.try_reserve_exact(1).map_err(|_| {
                                    EngineeringError::Capacity("PICS additional scope references")
                                })?;
                                additional.push(scope.path.as_ref());
                            }
                        }
                    }
                }
                let value = input
                    .declaration
                    .namespace_coverage(
                        Selection {
                            domain: input.domain,
                            logical_node: &node.name,
                            object: &object.name,
                        },
                        &additional,
                        NamespaceLimits {
                            max_work: remaining_work,
                            max_depth: 64,
                            max_bytes: remaining_coverage_bytes,
                        },
                        checkpoint,
                    )
                    .map_err(protocol_error)?;
                remaining_work = remaining_work.checked_sub(value.work_used).ok_or(
                    EngineeringError::Capacity("whole namespace extraction work"),
                )?;
                remaining_coverage_bytes = remaining_coverage_bytes
                    .checked_sub(value.reserved_bytes)
                    .ok_or(EngineeringError::Capacity("whole namespace coverage bytes"))?;
                coverage_bytes = coverage_bytes
                    .checked_add(value.reserved_bytes)
                    .ok_or(EngineeringError::Capacity("whole namespace coverage bytes"))?;
                output.charge(value.reserved_bytes)?;
                declarations
                    .try_reserve(1)
                    .map_err(|_| EngineeringError::Capacity("namespace declaration references"))?;
                declarations.push(value);
            }
            inputs
                .try_reserve(1)
                .map_err(|_| EngineeringError::Capacity("complete namespace LN inputs"))?;
            inputs.push(declarations);
        }
        let namespace_rules = match input.basis.rules {
            NamespaceRules::Iec71Edition2 => Rules::Iec71Edition2,
        };
        let presence_rules = match input.basis.presence_rules {
            PresenceRules::Tr9010Edition1 => RuleSet::Tr9010Edition1,
            PresenceRules::Iec71Amendment2020 => RuleSet::Iec71Amendment2020,
        };
        let profile = documentary.as_ref().and_then(|documentary| {
            input.observation.device(input.domain).map(|observation| {
                ng_proto_iec61850::nsd::profile::Context {
                    mapping: documentary.mapping(),
                    declaration_server: input.declaration,
                    observation_server: input.observation,
                    observation,
                    substitution: documentary.substitution(),
                }
            })
        });
        let result = set
            .assess_logical_device(
                domain,
                &inputs,
                ng_proto_iec61850::nsd::logical_node::DeviceContext {
                    namespace_rules,
                    presence_rules,
                    profile,
                },
                Limits {
                    max_work: remaining_work,
                    max_bytes: limits
                        .max_bytes
                        .checked_sub(coverage_bytes)
                        .and_then(|bytes| {
                            bytes.checked_sub(
                                documentary.as_ref().map_or(0, Documentary::reserved_bytes),
                            )
                        })
                        .ok_or(EngineeringError::Capacity(
                            "joined namespace assessment bytes",
                        ))?,
                    ..limits
                },
                &mut || {
                    checkpoint().map_err(|error| {
                        termination = Some(protocol_error(error));
                        ng_proto_iec61850::nsd::Error::Cancelled
                    })
                },
            )
            .map_err(|error| termination.take().unwrap_or_else(|| namespace_error(error)))?;
        remaining_work =
            remaining_work
                .checked_sub(result.work_used)
                .ok_or(EngineeringError::Capacity(
                    "joined namespace diagnostic work",
                ))?;
        output.charge(result.reserved_bytes)?;
        let types = ng_proto_iec61850::engineering::type_qualification::Assessment::compile(
            domain,
            input.observation,
            documentary.as_ref().and_then(Documentary::mapping),
            ng_proto_iec61850::mms::model::Limits {
                max_depth: limits.max_depth,
                max_array_elements: u32::MAX,
                max_bytes: output.remaining(),
            },
            remaining_work,
            checkpoint,
        )
        .map_err(protocol_error)?;
        remaining_work =
            remaining_work
                .checked_sub(types.work_used)
                .ok_or(EngineeringError::Capacity(
                    "joined complete source type work",
                ))?;
        output.charge(types.reserved_bytes)?;
        output.charge(
            types
                .scopes
                .len()
                .checked_mul(size_of::<SourceTypeScope>())
                .ok_or(EngineeringError::Capacity("complete source type output"))?,
        )?;
        let mut actual_types = Vec::new();
        actual_types
            .try_reserve_exact(types.scopes.len())
            .map_err(|_| EngineeringError::Capacity("complete source type output allocation"))?;
        for scope in &types.scopes {
            checkpoint().map_err(protocol_error)?;
            output.charge(128)?;
            actual_types.push(SourceTypeScope {
                logical_node: output.text(scope.logical_node)?,
                object: output.text(scope.object)?,
                functional_constraint: scope.functional_constraint.to_string(),
                relationship: RelationshipEvidence(scope.relationship).into(),
            });
        }
        let mut logical_nodes = Vec::new();
        for ((node, result), coverage) in domain
            .logical_nodes
            .iter()
            .zip(&result.logical_nodes)
            .zip(&inputs)
        {
            output
                .charge(size_of::<NamespaceLogicalNode>() + node.name.len() + input.domain.len())?;
            logical_nodes
                .try_reserve(1)
                .map_err(|_| EngineeringError::Capacity("namespace LN output"))?;
            let mut objects = Vec::new();
            for ((object, evidence), original) in
                node.objects.iter().zip(&result.objects).zip(coverage)
            {
                checkpoint().map_err(protocol_error)?;
                output.charge(size_of::<NamespaceObject>())?;
                objects
                    .try_reserve(1)
                    .map_err(|_| EngineeringError::Capacity("namespace object diagnostics"))?;
                let namespaces = &evidence.namespaces;
                let name = output.text(&object.name)?;
                let mut projection = Projection {
                    applicable_rules: matches!(
                        profile_applicability,
                        NamespaceProfileApplicability::DeclaredForRules { .. }
                    )
                    .then_some(namespace_rules),
                    namespaces: &set,
                    namespace_limits: limits,
                    originals: input.originals,
                    remaining_work: &mut remaining_work,
                    output,
                    checkpoint,
                    observation: input.observation,
                    domain: input.domain,
                    logical_node: &node.name,
                };
                let root_path = [PathComponent {
                    name: projection.output.text(&object.name)?.into_boxed_str(),
                    indices: Vec::new(),
                }];
                let observations = projection.observations(&root_path, original.root())?;
                let scopes = projection.scopes(&evidence.scopes)?;
                let conflict = evidence.conflict
                    || observations.has_conflict()
                    || scopes.iter().any(|scope| scope.conflict);
                let unresolved = evidence.unresolved
                    || observations.has_unknown()
                    || scopes.iter().any(|scope| scope.unresolved);
                objects.push(NamespaceObject {
                    name,
                    logical_device: projection.state(namespaces.ld)?,
                    logical_node: projection.state(namespaces.ln)?,
                    data: projection.state(namespaces.data)?,
                    cdc: projection.state(namespaces.cdc)?,
                    scopes,
                    observations,
                    conflict,
                    unresolved,
                });
            }
            let conflict = result.conflict || objects.iter().any(|object| object.conflict);
            let unresolved = result.unresolved || objects.iter().any(|object| object.unresolved);
            logical_nodes.push(NamespaceLogicalNode {
                domain: output.text(input.domain)?,
                logical_node: output.text(&node.name)?,
                object_count: node.objects.len(),
                objects,
                conflict,
                unresolved,
            });
        }
        checkpoint().map_err(protocol_error)?;
        Ok(NamespaceEvidence {
            profile_applicability,
            presence_applicability,
            originals: original_infos,
            logical_nodes,
            actual_types,
            runtime_qualified: false,
        })
    }
}

/// One host response adapter retains actual original ownership and output/cancellation authority.
struct Projection<'a, 'model> {
    applicable_rules: Option<Rules>,
    namespaces: &'a NamespaceSet<'model>,
    namespace_limits: Limits,
    originals: &'a [NamespaceOriginal<'model>],
    output: &'a mut PageBudget,
    remaining_work: &'a mut usize,
    checkpoint: &'a mut dyn FnMut() -> Result<(), ProtocolError>,
    observation: &'model Server,
    domain: &'a str,
    logical_node: &'a str,
}

impl Projection<'_, '_> {
    /// Return only the exact retained original owning this native component pointer.
    fn original_digest(
        &mut self,
        component: &ng_proto_iec61850::nsd::ComponentIdentity,
    ) -> Result<ng_gateway_sdk::engineering::AssetDigest, EngineeringError> {
        for original in self.originals {
            (self.checkpoint)().map_err(protocol_error)?;
            *self.remaining_work =
                self.remaining_work
                    .checked_sub(1)
                    .ok_or(EngineeringError::Capacity(
                        "namespace original identity work",
                    ))?;
            if original
                .model
                .identity()
                .component()
                .is_some_and(|actual| std::ptr::eq(actual, component))
            {
                return Ok(original.info.digest);
            }
        }
        Err(EngineeringError::Integrity(
            "namespace diagnostic owner is absent",
        ))
    }
    /// Join actual generation-bound read witnesses under the same work/output/cancellation budget.
    fn observations(
        &mut self,
        path: &[PathComponent],
        declaration: &ng_proto_iec61850::engineering::namespace::Declarations<'_>,
    ) -> Result<NamespaceObservations, EngineeringError> {
        let evidence = self
            .observation
            .namespace_observations(
                ng_proto_iec61850::engineering::namespace::Selection {
                    domain: self.domain,
                    logical_node: self.logical_node,
                    object: path,
                },
                ng_proto_iec61850::engineering::namespace::Limits {
                    max_work: *self.remaining_work,
                    max_depth: 64,
                },
                self.checkpoint,
            )
            .map_err(protocol_error)?;
        *self.remaining_work = self.remaining_work.checked_sub(evidence.work_used).ok_or(
            EngineeringError::Capacity("joined namespace observation work"),
        )?;
        let mut termination = None;
        let binding = self
            .namespaces
            .bind_observed_namespaces(
                declaration,
                &evidence,
                Limits {
                    max_work: *self.remaining_work,
                    ..self.namespace_limits
                },
                &mut || {
                    (self.checkpoint)().map_err(|error| {
                        termination = Some(protocol_error(error));
                        ng_proto_iec61850::nsd::Error::Cancelled
                    })
                },
            )
            .map_err(|error| termination.take().unwrap_or_else(|| namespace_error(error)))?;
        *self.remaining_work = self.remaining_work.checked_sub(binding.work_used).ok_or(
            EngineeringError::Capacity("joined actual namespace binding work"),
        )?;
        self.output.charge(binding.reserved_bytes)?;
        let effective = self
            .namespaces
            .effective_observed_namespaces(
                &binding,
                &evidence,
                ng_proto_iec61850::nsd::namespace::effective::Context {
                    rules: self.applicable_rules,
                    declaration,
                },
                Limits {
                    max_work: *self.remaining_work,
                    ..self.namespace_limits
                },
                &mut || {
                    (self.checkpoint)().map_err(|error| {
                        termination = Some(protocol_error(error));
                        ng_proto_iec61850::nsd::Error::Cancelled
                    })
                },
            )
            .map_err(|error| termination.take().unwrap_or_else(|| namespace_error(error)))?;
        *self.remaining_work = self.remaining_work.checked_sub(effective.work_used).ok_or(
            EngineeringError::Capacity("joined effective namespace work"),
        )?;
        self.output.charge(effective.reserved_bytes)?;
        let ObservedEvidence {
            ld, ln, data, cdc, ..
        } = evidence;
        self.output.charge(size_of::<NamespaceObservations>())?;
        Ok(NamespaceObservations {
            logical_device: self.observed_state(ld, binding.ld, effective.ld)?,
            logical_node: self.observed_state(ln, binding.ln, effective.ln)?,
            data: self.observed_state(data, binding.data, effective.data)?,
            cdc: self.observed_state(cdc, binding.cdc, effective.cdc)?,
        })
    }

    fn observed_state(
        &mut self,
        state: ObservedState<'_>,
        binding: NativeField<'_>,
        effective: NativeEffectiveState<'_>,
    ) -> Result<NamespaceObservedState, EngineeringError> {
        (self.checkpoint)().map_err(protocol_error)?;
        self.output.charge(size_of::<NamespaceObservedState>())?;
        let namespace_reference = match binding.reference {
            NativeReference::Matched(component) => NamespaceObservedReference::Matched {
                digest: self.original_digest(component)?,
            },
            NativeReference::Unknown(reason) => NamespaceObservedReference::Unknown {
                reason: match reason {
                    NativeObservedUnknown::TypeUnobserved => {
                        NamespaceObservedUnknown::TypeUnobserved
                    }
                    NativeObservedUnknown::ScopeAbsent => NamespaceObservedUnknown::ScopeAbsent,
                    NativeObservedUnknown::AttributeAbsent => {
                        NamespaceObservedUnknown::AttributeAbsent
                    }
                    NativeObservedUnknown::FunctionalConstraintAbsent => {
                        NamespaceObservedUnknown::FunctionalConstraintAbsent
                    }
                    NativeObservedUnknown::ReadUnobserved => {
                        NamespaceObservedUnknown::ReadUnobserved
                    }
                    NativeObservedUnknown::ReadFailure => NamespaceObservedUnknown::ReadFailure,
                    NativeObservedUnknown::SelectionUnavailable => {
                        NamespaceObservedUnknown::SelectionUnavailable
                    }
                    NativeObservedUnknown::SelectionRequired => {
                        NamespaceObservedUnknown::SelectionRequired
                    }
                    NativeObservedUnknown::MissingValue => NamespaceObservedUnknown::MissingValue,
                    NativeObservedUnknown::UnspecifiedRevision => {
                        NamespaceObservedUnknown::UnspecifiedRevision
                    }
                    NativeObservedUnknown::MissingOriginal => {
                        NamespaceObservedUnknown::MissingOriginal
                    }
                },
            },
            NativeReference::Conflict(reason) => NamespaceObservedReference::Conflict {
                reason: ConflictEvidence(reason).into(),
            },
        };
        let declaration_comparison = match binding.comparison {
            NativeComparison::Agreement => NamespaceObservedComparison::Agreement,
            NativeComparison::Conflict => NamespaceObservedComparison::Conflict,
            NativeComparison::Unknown(reason) => NamespaceObservedComparison::Unknown {
                reason: match reason {
                    NativeComparisonUnknown::ActualValueUnproven => {
                        NamespaceComparisonUnknown::ActualValueUnproven
                    }
                    NativeComparisonUnknown::DeclarationAbsent => {
                        NamespaceComparisonUnknown::DeclarationAbsent
                    }
                    NativeComparisonUnknown::DeclarationUnobserved => {
                        NamespaceComparisonUnknown::DeclarationUnobserved
                    }
                    NativeComparisonUnknown::DeclarationUnspecified => {
                        NamespaceComparisonUnknown::DeclarationUnspecified
                    }
                    NativeComparisonUnknown::SettingGroup => {
                        NamespaceComparisonUnknown::SettingGroup
                    }
                },
            },
        };
        let effective_namespace = match effective {
            NativeEffectiveState::Known(value) => NamespaceEffectiveState::Known {
                digest: self.original_digest(value.component)?,
                origin: match value.origin {
                    NativeEffectiveOrigin::Observed(level) => NamespaceEffectiveOrigin::Observed {
                        level: LevelEvidence(level).into(),
                    },
                    NativeEffectiveOrigin::Hierarchy(level) => {
                        NamespaceEffectiveOrigin::Hierarchy {
                            level: LevelEvidence(level).into(),
                        }
                    }
                    NativeEffectiveOrigin::Definition {
                        namespace,
                        observed_level,
                    } => NamespaceEffectiveOrigin::Definition {
                        namespace_digest: self.original_digest(namespace)?,
                        observed_level: LevelEvidence(observed_level).into(),
                    },
                },
            },
            NativeEffectiveState::Unknown(reason) => NamespaceEffectiveState::Unknown {
                reason: match reason {
                    NativeEffectiveUnknown::Binding(_) => match &namespace_reference {
                        NamespaceObservedReference::Unknown { reason } => {
                            NamespaceEffectiveUnknown::Binding { reason: *reason }
                        }
                        _ => {
                            return Err(EngineeringError::Integrity(
                                "effective namespace unknown differs from explicit binding",
                            ))
                        }
                    },
                    NativeEffectiveUnknown::ProfileUnestablished => {
                        NamespaceEffectiveUnknown::ProfileUnestablished
                    }
                    NativeEffectiveUnknown::ParentUnestablished => {
                        NamespaceEffectiveUnknown::ParentUnestablished
                    }
                    NativeEffectiveUnknown::CdcDefinitionUnestablished => {
                        NamespaceEffectiveUnknown::CdcDefinitionUnestablished
                    }
                },
            },
            NativeEffectiveState::Conflict(reason) => NamespaceEffectiveState::Conflict {
                reason: ConflictEvidence(reason).into(),
            },
        };
        let type_evidence = match state.type_evidence {
            TypeEvidence::Unobserved => NamespaceTypeEvidence::Unobserved,
            TypeEvidence::ScopeAbsent => NamespaceTypeEvidence::ScopeAbsent,
            TypeEvidence::AttributeAbsent => NamespaceTypeEvidence::AttributeAbsent,
            TypeEvidence::FunctionalConstraintAbsent => {
                NamespaceTypeEvidence::FunctionalConstraintAbsent
            }
            TypeEvidence::Present { node, projection } => NamespaceTypeEvidence::Present {
                definition: self.output.definition(node)?,
                dimensions: self.output.dimensions(&projection.array_dimensions)?,
                structure_packed: projection.structure_packed,
            },
        };
        let read_evidence = match state.read_evidence {
            ReadEvidence::Unobserved => NamespaceReadEvidence::Unobserved,
            ReadEvidence::Success => NamespaceReadEvidence::Success,
            ReadEvidence::Failure(error) => {
                self.output.charge(64)?;
                NamespaceReadEvidence::Failure {
                    code: i128::from(error).to_string(),
                }
            }
        };
        let selection = match state.selection {
            SelectionEvidence::Unavailable => NamespaceSelectionEvidence::Unavailable,
            SelectionEvidence::Concrete => NamespaceSelectionEvidence::Concrete,
            SelectionEvidence::Required => NamespaceSelectionEvidence::Required,
            SelectionEvidence::Invalid => NamespaceSelectionEvidence::Invalid,
        };
        let value = state
            .value
            .map(|value| self.read_value(value, 0))
            .transpose()?;
        Ok(NamespaceObservedState {
            effective_namespace,
            namespace_reference,
            declaration_comparison,
            type_evidence,
            read_evidence,
            selection,
            value,
        })
    }

    /// Every exact native choice shares the host's work, depth, bytes and cancellation envelope.
    fn read_value(
        &mut self,
        value: &Data<'_>,
        depth: usize,
    ) -> Result<NamespaceReadValue, EngineeringError> {
        (self.checkpoint)().map_err(protocol_error)?;
        if depth > 64 {
            return Err(EngineeringError::Capacity("namespace read output depth"));
        }
        *self.remaining_work = self
            .remaining_work
            .checked_sub(1)
            .ok_or(EngineeringError::Capacity("namespace read output work"))?;
        self.output.charge(size_of::<NamespaceReadValue>() + 128)?;
        Ok(match value {
            Data::Array(values) | Data::Structure(values) => {
                self.output.charge(
                    values
                        .len()
                        .checked_mul(size_of::<NamespaceReadValue>())
                        .ok_or(EngineeringError::Capacity(
                            "namespace aggregate value bytes",
                        ))?,
                )?;
                let mut result = Vec::new();
                result.try_reserve_exact(values.len()).map_err(|_| {
                    EngineeringError::Capacity("namespace aggregate value allocation")
                })?;
                for value in values {
                    result.push(self.read_value(value, depth + 1)?);
                }
                if matches!(value, Data::Array(_)) {
                    NamespaceReadValue::Array { values: result }
                } else {
                    NamespaceReadValue::Structure { values: result }
                }
            }
            Data::Boolean(value) => NamespaceReadValue::Boolean { value: *value },
            Data::Integer(value) => {
                self.output.charge(128)?;
                NamespaceReadValue::Integer {
                    value: value.to_string(),
                }
            }
            Data::Unsigned(value) => {
                self.output.charge(128)?;
                NamespaceReadValue::Unsigned {
                    value: value.to_string(),
                }
            }
            Data::Float(FloatingPoint::Binary32(bits)) => NamespaceReadValue::Binary32 {
                hex: self.output.hex(&bits.to_be_bytes())?,
            },
            Data::Float(FloatingPoint::Binary64(bits)) => NamespaceReadValue::Binary64 {
                hex: self.output.hex(&bits.to_be_bytes())?,
            },
            Data::BitString(bits_value) | Data::BooleanArray(bits_value) => {
                let bits = bits_value.as_bits().map_err(protocol_error)?;
                *self.remaining_work = self
                    .remaining_work
                    .checked_sub(bits.bytes().len())
                    .ok_or(EngineeringError::Capacity("namespace read octet work"))?;
                let hex = self.output.hex(bits.bytes())?;
                if matches!(value, Data::BitString(_)) {
                    NamespaceReadValue::BitString {
                        hex,
                        unused_bits: bits.unused_bits(),
                    }
                } else {
                    NamespaceReadValue::BooleanArray {
                        hex,
                        unused_bits: bits.unused_bits(),
                    }
                }
            }
            Data::OctetString(bytes) => {
                *self.remaining_work = self
                    .remaining_work
                    .checked_sub(bytes.len())
                    .ok_or(EngineeringError::Capacity("namespace read octet work"))?;
                NamespaceReadValue::OctetString {
                    hex: self.output.hex(bytes)?,
                }
            }
            Data::VisibleString(text_value) | Data::MmsString(text_value) => {
                *self.remaining_work = self
                    .remaining_work
                    .checked_sub(text_value.len())
                    .ok_or(EngineeringError::Capacity("namespace read lexical work"))?;
                let text = self.output.text(text_value)?;
                if matches!(value, Data::VisibleString(_)) {
                    NamespaceReadValue::VisibleString { value: text }
                } else {
                    NamespaceReadValue::MmsString { value: text }
                }
            }
            Data::BinaryTime(value) => NamespaceReadValue::BinaryTime {
                hex: self.output.hex(match value {
                    BinaryTime::TimeOnly(bytes) => bytes,
                    BinaryTime::TimeAndDate(bytes) => bytes,
                })?,
            },
            Data::UtcTime(bytes) => NamespaceReadValue::UtcTime {
                hex: self.output.hex(bytes)?,
            },
            Data::ObjectIdentifier(value) => {
                *self.remaining_work = self
                    .remaining_work
                    .checked_sub(value.contents().len())
                    .ok_or(EngineeringError::Capacity("namespace read OID work"))?;
                NamespaceReadValue::ObjectIdentifier {
                    hex: self.output.hex(value.contents())?,
                }
            }
        })
    }

    /// Compact scope descriptors preserve independent axes and actual concrete prefix identity.
    fn scopes(
        &mut self,
        values: &[ng_proto_iec61850::nsd::logical_node::NamespaceScope<'_, '_>],
    ) -> Result<Vec<NamespaceScope>, EngineeringError> {
        self.output.charge(
            values
                .len()
                .saturating_mul(size_of::<NamespaceScope>() + 128),
        )?;
        let mut scopes = Vec::new();
        scopes
            .try_reserve_exact(values.len())
            .map_err(|_| EngineeringError::Capacity("namespace scope output"))?;
        for scope in values {
            (self.checkpoint)().map_err(protocol_error)?;
            let mut path = Vec::new();
            self.output.charge(
                scope
                    .path
                    .len()
                    .saturating_mul(size_of::<NamespacePathPart>()),
            )?;
            path.try_reserve_exact(scope.path.len())
                .map_err(|_| EngineeringError::Capacity("namespace scope path output"))?;
            for node in &scope.path {
                let cost = node
                    .array_dimensions
                    .iter()
                    .fold(1 + node.name.len(), |total, axis| {
                        total.saturating_add(
                            1 + axis
                                .count_reference
                                .as_ref()
                                .map_or(0, |reference| reference.name.len()),
                        )
                    });
                *self.remaining_work = self
                    .remaining_work
                    .checked_sub(cost)
                    .ok_or(EngineeringError::Capacity("namespace scope path work"))?;
                path.push(NamespacePathPart {
                    name: self.output.text(&node.name)?,
                    dimensions: self.output.dimensions(&node.array_dimensions)?,
                });
            }
            let position = match scope.position {
                Position::Template {
                    remaining_instances,
                } => {
                    self.output.charge(64)?;
                    NamespacePosition::Template {
                        remaining_instances: remaining_instances.map(|value| value.to_string()),
                    }
                }
                Position::Instance { path, bounds_known } => {
                    self.output
                        .charge(path.len().saturating_mul(size_of::<Vec<u32>>() + 32))?;
                    let mut indices = Vec::new();
                    indices
                        .try_reserve_exact(path.len())
                        .map_err(|_| EngineeringError::Capacity("namespace scope indices"))?;
                    for part in path {
                        *self.remaining_work = self
                            .remaining_work
                            .checked_sub(1 + part.indices.len())
                            .ok_or(EngineeringError::Capacity("namespace scope index work"))?;
                        self.output
                            .charge(part.indices.len().saturating_mul(size_of::<u32>() + 16))?;
                        let mut values = Vec::new();
                        values.try_reserve_exact(part.indices.len()).map_err(|_| {
                            EngineeringError::Capacity("namespace scope axis indices")
                        })?;
                        values.extend_from_slice(&part.indices);
                        indices.push(values);
                    }
                    NamespacePosition::Instance {
                        indices,
                        bounds_known,
                    }
                }
            };
            let mut template_path = Vec::new();
            let observation_path = match scope.position {
                Position::Instance { path, .. } => path,
                Position::Template { .. } => {
                    self.output
                        .charge(scope.path.len().saturating_mul(size_of::<PathComponent>()))?;
                    template_path
                        .try_reserve_exact(scope.path.len())
                        .map_err(|_| EngineeringError::Capacity("namespace observation path"))?;
                    for node in &scope.path {
                        template_path.push(PathComponent {
                            name: self.output.text(&node.name)?.into_boxed_str(),
                            indices: Vec::new(),
                        });
                    }
                    &template_path
                }
            };
            let observations = self.observations(observation_path, &scope.declarations)?;
            let conflict = scope.conflict || observations.has_conflict();
            let unresolved = scope.unresolved || observations.has_unknown();
            self.output.charge(size_of::<NamespacePresence>() + 128)?;
            let presence = match &scope.presence {
                Some(PresenceAssessment::Satisfied) => NamespacePresence::Satisfied,
                Some(PresenceAssessment::Violated { member, violation }) => {
                    NamespacePresence::Violated {
                        digest: self.original_digest(member.component().ok_or(
                            EngineeringError::Integrity("presence violation owner is absent"),
                        )?)?,
                        member: self.output.text(member.attribute("name").ok_or(
                            EngineeringError::Integrity("presence violation member name is absent"),
                        )?)?,
                        source_offset: member.offset(),
                        reason: match violation {
                            PresenceViolation::Missing => NamespacePresenceViolation::Missing,
                            PresenceViolation::Cardinality => {
                                NamespacePresenceViolation::Cardinality
                            }
                            PresenceViolation::Forbidden => NamespacePresenceViolation::Forbidden,
                            PresenceViolation::Numbering => NamespacePresenceViolation::Numbering,
                            PresenceViolation::Group => NamespacePresenceViolation::Group,
                        },
                    }
                }
                None | Some(PresenceAssessment::Indeterminate) => NamespacePresence::Unknown,
            };
            scopes.push(NamespaceScope {
                path,
                position,
                declarations: NamespaceDeclarations {
                    logical_device: self.declaration(&scope.declarations.ld)?,
                    logical_node: self.declaration(&scope.declarations.ln)?,
                    data: self.declaration(&scope.declarations.data)?,
                    cdc: self.declaration(&scope.declarations.cdc)?,
                },
                observations,
                presence,
                substitution: match scope.substitution {
                    ng_proto_iec61850::nsd::profile::SubstitutionEvidence::Unknown => NamespaceSubstitution::Unknown,
                    ng_proto_iec61850::nsd::profile::SubstitutionEvidence::Declared { support, source, observed_sv } => NamespaceSubstitution::Declared {
                        source: source.into(), observed_sv,
                        locator: self.output.text(scope.substitution_locator.as_deref().ok_or(EngineeringError::Integrity("PICS source locator missing from declared scope"))?)?,
                        support: match support { ng_proto_iec61850::nsd::profile::Support::Supported => ng_gateway_sdk::engineering::declarations::SupportDeclaration::Supported, ng_proto_iec61850::nsd::profile::Support::Unsupported => ng_gateway_sdk::engineering::declarations::SupportDeclaration::Unsupported },
                    },
                },
                control_model: match scope.control_model {
                    ng_proto_iec61850::nsd::profile::ControlModelEvidence::NotApplicable=>NamespaceControlModel::NotApplicable,
                    ng_proto_iec61850::nsd::profile::ControlModelEvidence::Unknown=>NamespaceControlModel::Unknown,
                    evidence @ ng_proto_iec61850::nsd::profile::ControlModelEvidence::Declared {declared,observation}=>NamespaceControlModel::Declared {
                        value:self.output.text(&declared.to_string())?,
                        conflict:evidence.conflict(),
                        observation:match observation {
                            ng_proto_iec61850::nsd::profile::ControlModelObservation::Unestablished=>NamespaceControlModelObservation::Unestablished,
                            ng_proto_iec61850::nsd::profile::ControlModelObservation::ReadFailure=>NamespaceControlModelObservation::ReadFailure,
                            ng_proto_iec61850::nsd::profile::ControlModelObservation::Invalid=>NamespaceControlModelObservation::Invalid,
                            ng_proto_iec61850::nsd::profile::ControlModelObservation::Value(value)=>NamespaceControlModelObservation::Value {value:self.output.text(&value.to_string())?},
                        },
                    },
                },
                logical_device: self.state(scope.namespaces.ld)?,
                logical_node: self.state(scope.namespaces.ln)?,
                data: self.state(scope.namespaces.data)?,
                cdc: self.state(scope.namespaces.cdc)?,
                conflict,
                unresolved,
            });
        }
        Ok(scopes)
    }

    /// Preserve every source group/value while keeping value kind independent from value origin.
    fn declaration(
        &mut self,
        attribute: &Attribute<'_>,
    ) -> Result<NamespaceAttributeDeclaration, EngineeringError> {
        (self.checkpoint)().map_err(protocol_error)?;
        self.output.charge(
            size_of::<NamespaceAttributeDeclaration>()
                + attribute
                    .values
                    .len()
                    .saturating_mul(size_of::<NamespaceDeclaredValue>() + 64),
        )?;
        *self.remaining_work = self
            .remaining_work
            .checked_sub(1 + attribute.values.len())
            .ok_or(EngineeringError::Capacity(
                "namespace declaration value work",
            ))?;
        let mut values = Vec::new();
        values
            .try_reserve_exact(attribute.values.len())
            .map_err(|_| EngineeringError::Capacity("namespace declared values"))?;
        for value in attribute.values {
            (self.checkpoint)().map_err(protocol_error)?;
            *self.remaining_work = self
                .remaining_work
                .checked_sub(1 + value.lexical.len())
                .ok_or(EngineeringError::Capacity(
                    "namespace declaration lexical work",
                ))?;
            values.push(NamespaceDeclaredValue {
                lexical: self.output.text(&value.lexical)?,
                setting_group: value.setting_group,
            });
        }
        let resolution = match attribute.resolution {
            Resolution::Absent => NamespaceResolution::Absent,
            Resolution::Unobserved => NamespaceResolution::Unobserved,
            Resolution::Unspecified => NamespaceResolution::Unspecified,
            Resolution::SettingGroupRequired => NamespaceResolution::SettingGroupRequired,
            Resolution::Unique(_) => NamespaceResolution::Unique,
        };
        let origin = attribute.origin.map(|origin| match origin {
            Origin::Template(_) => NamespaceOrigin::Template,
            Origin::Instance(_) => NamespaceOrigin::Instance,
        });
        self.output.charge(64)?;
        let value_kind = attribute
            .value_kind
            .map(|kind| self.output.text(&kind.to_string()))
            .transpose()?;
        Ok(NamespaceAttributeDeclaration {
            resolution,
            origin,
            value_kind,
            values,
        })
    }

    /// Project actual borrowed states while preserving exact pinned owners and shared response admission.
    fn state(&mut self, state: NativeState<'_, '_>) -> Result<NamespaceState, EngineeringError> {
        (self.checkpoint)().map_err(protocol_error)?;
        *self.remaining_work = self
            .remaining_work
            .checked_sub(1 + self.originals.len())
            .ok_or(EngineeringError::Capacity(
                "namespace diagnostic owner work",
            ))?;
        self.output.charge(size_of::<NamespaceState>() + 256)?;
        match state {
            NativeState::Matched { component, value } => Ok(NamespaceState::Matched {
                digest: self.original_digest(component)?,
                value: self.value(value)?,
            }),
            NativeState::Definition(original) => Ok(NamespaceState::Definition {
                digest: self.original_digest(original.component().ok_or(
                    EngineeringError::Integrity("namespace definition component is absent"),
                )?)?,
                name: self.output.text(original.attribute("name").ok_or(
                    EngineeringError::Integrity("namespace definition name is absent"),
                )?)?,
                source_offset: original.offset(),
            }),
            NativeState::Unknown { reason, value } => Ok(NamespaceState::Unknown {
                reason: match reason {
                    NativeUnknown::MissingBase => NamespaceUnknown::MissingBase,
                    NativeUnknown::UnspecifiedValue => NamespaceUnknown::UnspecifiedValue,
                    NativeUnknown::Unobserved => NamespaceUnknown::Unobserved,
                    NativeUnknown::SettingGroup => NamespaceUnknown::SettingGroup,
                    NativeUnknown::UnspecifiedRevision => NamespaceUnknown::UnspecifiedRevision,
                    NativeUnknown::MissingOriginal => NamespaceUnknown::MissingOriginal,
                    NativeUnknown::MissingType => NamespaceUnknown::MissingType,
                    NativeUnknown::MissingDefinition => NamespaceUnknown::MissingDefinition,
                },
                value: value.map(|value| self.value(value)).transpose()?,
            }),
        }
    }

    /// Response projection retains exact lexical provenance under the same work/byte admission.
    fn value(&mut self, value: NativeValue<'_>) -> Result<NamespaceValue, EngineeringError> {
        *self.remaining_work = self
            .remaining_work
            .checked_sub(1 + value.declaration.lexical.len())
            .ok_or(EngineeringError::Capacity(
                "namespace diagnostic value work",
            ))?;
        self.output.charge(size_of::<NamespaceValue>())?;
        Ok(NamespaceValue {
            lexical: self.output.text(&value.declaration.lexical)?,
            origin: match value.origin {
                ng_proto_iec61850::engineering::namespace::Origin::Template(_) => {
                    NamespaceOrigin::Template
                }
                ng_proto_iec61850::engineering::namespace::Origin::Instance(_) => {
                    NamespaceOrigin::Instance
                }
            },
            level: match value.level {
                ng_proto_iec61850::nsd::namespace::Level::LogicalDevice => {
                    NamespaceLevel::LogicalDevice
                }
                ng_proto_iec61850::nsd::namespace::Level::LogicalNode => {
                    NamespaceLevel::LogicalNode
                }
                ng_proto_iec61850::nsd::namespace::Level::Data => NamespaceLevel::Data,
                ng_proto_iec61850::nsd::namespace::Level::Cdc => NamespaceLevel::Cdc,
            },
        })
    }
}

/// Preserve host deadline/cancellation/capacity categories at the protocol boundary.
fn protocol_error(error: ProtocolError) -> EngineeringError {
    match error {
        ProtocolError::Cancelled => EngineeringError::Stopping,
        ProtocolError::DeadlineExceeded => EngineeringError::Deadline,
        ProtocolError::LimitExceeded { .. } | ProtocolError::AllocationFailed => {
            EngineeringError::Capacity("namespace declaration work")
        }
        other => EngineeringError::InvalidInput(other.to_string()),
    }
}

/// Original graph failures remain input evidence failures; no partially qualified output is returned.
fn namespace_error(error: ng_proto_iec61850::nsd::Error) -> EngineeringError {
    match error {
        ng_proto_iec61850::nsd::Error::Cancelled => EngineeringError::Stopping,
        ng_proto_iec61850::nsd::Error::Capacity { .. } => {
            EngineeringError::Capacity("namespace source graph/instance")
        }
        other => EngineeringError::InvalidInput(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{PageBudget, Projection};
    use ng_gateway_error::engineering::EngineeringError;
    use ng_proto_iec61850::{
        engineering::namespace::{Limits as DeclarationLimits, Selection as DeclarationSelection},
        nsd::set::{Limits as SetLimits, NamespaceSet},
    };
    use ng_proto_iec61850::{
        engineering::{
            observation::{Fcd, Input, Limits},
            FunctionalConstraint, Model, PathComponent,
        },
        error::ProtocolError,
        mms::{
            codec::{TypeComponent, TypeSpecification},
            data::{AccessError, AccessResult, Data},
        },
    };
    use serde_json::json;
    use std::error::Error;

    /// Definition defaults keep the resolved original and actual context independent on the wire.
    #[test]
    fn host_definition_default_retains_exact_original_context_without_manufacturing_a_read(
    ) -> Result<(), Box<dyn Error>> {
        use super::super::{goose::NamespaceOriginal, input::Source};
        use bytes::Bytes;
        use ng_gateway_models::domain::engineering::AssetInfo;
        use ng_gateway_sdk::engineering::NsdRole;
        use ng_proto_iec61850::{
            engineering::namespace::observation::{
                ReadEvidence, SelectionEvidence, State, TypeEvidence,
            },
            nsd::namespace::{
                effective::{Origin, State as Effective, Value},
                observed::{Comparison, ComparisonUnknown, Field, Reference, Unknown},
                Level,
            },
        };
        let original = |id: &str| {
            let bytes = format!(
                r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="{id}" version="2007" revision="B" namespaceType="private"/>"#
            );
            Source::parse_nsd(
                Bytes::from(bytes),
                NsdRole::Data,
                ng_proto_iec61850::nsd::Limits::default(),
                &mut || Ok(()),
            )
        };
        let (base_source, base) = original("CDC")?;
        let (context_source, context) = original("LN")?;
        let info = |source: &Source| AssetInfo {
            digest: source.digest,
            size_bytes: source.original.len() as u64,
            source: source.metadata(),
            imported_by: "user:1".into(),
            created_at: chrono::Utc::now(),
        };
        let base_info = info(&base_source);
        let context_info = info(&context_source);
        let originals = [
            NamespaceOriginal {
                model: &base,
                info: &base_info,
            },
            NamespaceOriginal {
                model: &context,
                info: &context_info,
            },
        ];
        let namespaces =
            NamespaceSet::resolve([&base, &context], [], SetLimits::default(), &mut || Ok(()))?;
        let observation = Model::from_observations(
            Input {
                variable_directories: &[],
                domains: &[],
                named_types: &[],
                fcds: &[],
                data_sets: &[],
                reports: &[],
            },
            Limits::default(),
        )?;
        let mut output = PageBudget::new(1024 * 1024);
        let mut work = 100_000;
        let mut checkpoint = || Ok(());
        let mut projection = Projection {
            applicable_rules: None,
            namespaces: &namespaces,
            namespace_limits: SetLimits::default(),
            originals: &originals,
            output: &mut output,
            remaining_work: &mut work,
            checkpoint: &mut checkpoint,
            observation: &observation.servers()[0],
            domain: "Plant",
            logical_node: "GGIO1",
        };
        let state = projection.observed_state(
            State {
                type_evidence: TypeEvidence::AttributeAbsent,
                read_evidence: ReadEvidence::Success,
                selection: SelectionEvidence::Concrete,
                value: None,
            },
            Field {
                reference: Reference::Unknown(Unknown::AttributeAbsent),
                comparison: Comparison::Unknown(ComparisonUnknown::ActualValueUnproven),
            },
            Effective::Known(Value {
                component: base.identity().component().ok_or("CDC component")?,
                origin: Origin::Definition {
                    namespace: context.identity().component().ok_or("context component")?,
                    observed_level: Level::LogicalNode,
                },
            }),
        )?;
        let wire = serde_json::to_value(state)?;
        assert_eq!(
            wire["effectiveNamespace"],
            json!({"status":"known", "digest":base_info.digest, "origin":{"kind":"definition","namespaceDigest":context_info.digest,"observedLevel":"logicalNode"}})
        );
        assert_eq!(
            wire["namespaceReference"],
            json!({"status":"unknown","reason":"attributeAbsent"})
        );
        assert_eq!(wire["readEvidence"], json!({"status":"success"}));
        assert_eq!(wire["value"], serde_json::Value::Null);
        Ok(())
    }

    #[test]
    fn host_observation_facts_keep_absence_failure_selection_and_wrong_type_raw_value(
    ) -> Result<(), Box<dyn Error>> {
        let specification = TypeSpecification::Structure {
            packed: false,
            components: vec![TypeComponent {
                name: Some("sub".into()),
                specification: TypeSpecification::Array {
                    packed: false,
                    elements: 2,
                    element: Box::new(TypeSpecification::Structure {
                        packed: false,
                        components: vec![TypeComponent {
                            name: Some("dataNs".into()),
                            specification: TypeSpecification::Boolean,
                        }],
                    }),
                },
            }],
        };
        let success = AccessResult::Success(Data::Structure(vec![Data::Array(vec![
            Data::Structure(vec![Data::Boolean(true)]),
            Data::Structure(vec![Data::Boolean(false)]),
        ])]));
        let failure = AccessResult::Failure(AccessError::Other(1234));
        for read in [&success, &failure] {
            let roots = [Fcd {
                domain: "Plant",
                logical_node: "GGIO1",
                object: "Ind",
                functional_constraint: FunctionalConstraint::Ex,
                specification: &specification,
                read: Some(read),
            }];
            let model = Model::from_observations(
                Input {
                    variable_directories: &[],
                    domains: &["Plant"],
                    named_types: &[],
                    fcds: &roots,
                    data_sets: &[],
                    reports: &[],
                },
                Limits::default(),
            )?;
            let mut output = PageBudget::new(1024 * 1024);
            let mut work = 100_000;
            let mut checkpoint = || Ok(());
            let namespaces = NamespaceSet::resolve([], [], SetLimits::default(), &mut || Ok(()))?;
            let declaration = model.servers()[0].namespace_declarations(
                DeclarationSelection {
                    domain: "Plant",
                    logical_node: "GGIO1",
                    object: &[PathComponent {
                        name: "Ind".into(),
                        indices: vec![],
                    }],
                },
                DeclarationLimits::default(),
                &mut || Ok(()),
            )?;
            let mut projection = Projection {
                applicable_rules: None,
                namespaces: &namespaces,
                namespace_limits: SetLimits::default(),
                observation: &model.servers()[0],
                domain: "Plant",
                logical_node: "GGIO1",
                originals: &[],
                remaining_work: &mut work,
                output: &mut output,
                checkpoint: &mut checkpoint,
            };
            let mut path = [
                PathComponent {
                    name: "Ind".into(),
                    indices: vec![],
                },
                PathComponent {
                    name: "sub".into(),
                    indices: vec![],
                },
            ];
            let template = serde_json::to_value(projection.observations(&path, &declaration)?)?;
            assert_eq!(template["data"]["typeEvidence"]["status"], "present");
            assert_eq!(
                template["data"]["typeEvidence"]["definition"]["dataType"]["name"],
                "boolean"
            );
            assert_eq!(template["cdc"]["typeEvidence"]["status"], "attributeAbsent");
            assert_eq!(
                template["data"]["namespaceReference"],
                json!({"status":"conflict","reason":"primitiveRepresentation"})
            );
            assert_eq!(
                template["cdc"]["namespaceReference"],
                json!({"status":"unknown","reason":"attributeAbsent"})
            );
            assert_eq!(
                template["data"]["declarationComparison"],
                json!({"status":"unknown","reason":"actualValueUnproven"})
            );
            assert_eq!(template["data"]["selection"], "required");
            assert_eq!(template["cdc"]["selection"], "required");
            assert_eq!(template["data"]["value"], serde_json::Value::Null);
            let expected = if matches!(read, AccessResult::Success(_)) {
                json!({"status":"success"})
            } else {
                json!({"status":"failure","code":"1234"})
            };
            assert_eq!(template["data"]["readEvidence"], expected);
            assert_eq!(template["cdc"]["readEvidence"], expected);
            path[1].indices.push(0);
            let concrete = serde_json::to_value(projection.observations(&path, &declaration)?)?;
            assert_eq!(concrete["data"]["selection"], "concrete");
            assert_eq!(
                concrete["data"]["value"],
                if matches!(read, AccessResult::Success(_)) {
                    json!({"kind":"boolean","value":true})
                } else {
                    serde_json::Value::Null
                }
            );
        }
        Ok(())
    }

    #[test]
    fn native_metadata_projection_rejects_budget_and_late_cancellation_without_partial_facts(
    ) -> Result<(), Box<dyn Error>> {
        let model = Model::from_observations(
            Input {
                variable_directories: &[],
                domains: &[],
                named_types: &[],
                fcds: &[],
                data_sets: &[],
                reports: &[],
            },
            Limits::default(),
        )?;
        let mut output = PageBudget::new(16);
        let mut work = 100_000;
        let mut checkpoint = || Ok(());
        let namespaces = NamespaceSet::resolve([], [], SetLimits::default(), &mut || Ok(()))?;
        let declared = ng_proto_iec61850::scl::Document::parse(
            include_bytes!(
                "../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
            ),
            ng_proto_iec61850::scl::Limits::default(),
        )?
        .compile()?;
        let declaration = declared.servers()[0].namespace_declarations(
            DeclarationSelection {
                domain: "PlantDomain",
                logical_node: "GGIO1",
                object: &[PathComponent {
                    name: "Ind".into(),
                    indices: vec![],
                }],
            },
            DeclarationLimits::default(),
            &mut || Ok(()),
        )?;
        let mut projection = Projection {
            applicable_rules: None,
            namespaces: &namespaces,
            namespace_limits: SetLimits::default(),
            observation: &model.servers()[0],
            domain: "Plant",
            logical_node: "GGIO1",
            originals: &[],
            remaining_work: &mut work,
            output: &mut output,
            checkpoint: &mut checkpoint,
        };
        let path = [PathComponent {
            name: "Ind".into(),
            indices: vec![],
        }];
        assert!(matches!(
            projection.observations(&path, &declaration),
            Err(EngineeringError::Capacity(_))
        ));
        let mut output = PageBudget::new(1024 * 1024);
        let mut work = 100_000;
        let mut visits = 0;
        let mut checkpoint = || {
            visits += 1;
            if visits >= 2 {
                Err(ProtocolError::Cancelled)
            } else {
                Ok(())
            }
        };
        let mut projection = Projection {
            applicable_rules: None,
            namespaces: &namespaces,
            namespace_limits: SetLimits::default(),
            observation: &model.servers()[0],
            domain: "Plant",
            logical_node: "GGIO1",
            originals: &[],
            remaining_work: &mut work,
            output: &mut output,
            checkpoint: &mut checkpoint,
        };
        assert!(matches!(
            projection.observations(&path, &declaration),
            Err(EngineeringError::Stopping)
        ));
        Ok(())
    }

    #[test]
    fn capture_time_71_declaration_scope_and_exact_edition_control_rule_applicability(
    ) -> Result<(), Box<dyn Error>> {
        use ng_gateway_models::{
            domain::{
                engineering_publication::EngineeringPublicationRecord,
                ied_contract::{CapturedContract, CapturedDeclarations},
            },
            settings::EngineeringSettings,
        };
        use ng_gateway_sdk::engineering::declarations::{
            DocumentReference, DocumentRole, Edition, IedContract, PartDeclaration, StandardPart,
        };
        use ng_gateway_sdk::engineering::namespaces::NamespaceBasis;
        use ng_gateway_sdk::engineering::AssetDigest;
        let declared = ng_proto_iec61850::scl::Document::parse(
            include_bytes!(
                "../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
            ),
            ng_proto_iec61850::scl::Limits::default(),
        )?
        .compile()?;
        let actual = Model::from_observations(
            Input {
                variable_directories: &[],
                domains: &["PlantDomain"],
                named_types: &[],
                fcds: &[],
                data_sets: &[],
                reports: &[],
            },
            Limits::default(),
        )?;
        let basis = NamespaceBasis {
            rules: ng_gateway_sdk::engineering::namespaces::NamespaceRules::Iec71Edition2,
            presence_rules: ng_gateway_sdk::engineering::namespaces::PresenceRules::Tr9010Edition1,
            data: vec![],
            services: vec![],
        };
        for (edition, domain, expected) in [
            (None, "PlantDomain", "partNotDeclared"),
            (
                Some(Edition {
                    major: 2,
                    amendment: 0,
                }),
                "OtherDomain",
                "domainNotDeclared",
            ),
            (
                Some(Edition {
                    major: 1,
                    amendment: 0,
                }),
                "PlantDomain",
                "unqualifiedEdition",
            ),
            (
                Some(Edition {
                    major: 2,
                    amendment: 1,
                }),
                "PlantDomain",
                "unqualifiedEdition",
            ),
            (
                Some(Edition {
                    major: 2,
                    amendment: 0,
                }),
                "PlantDomain",
                "declaredForRules",
            ),
        ] {
            let claims = CapturedDeclarations::Published {
                snapshot: Box::new(CapturedContract {
                    publication: EngineeringPublicationRecord {
                        channel_id: 9,
                        desired_revision: "3".into(),
                        base_revision: Some("2".into()),
                        source_digest: AssetDigest::from([1; 32]),
                        preview_digest: AssetDigest::from([2; 32]),
                        published_by: "user:1".into(),
                        created_at: chrono::Utc::now(),
                    },
                    contract: IedContract {
                        substitution: vec![],
                        manufacturer: None,
                        model: None,
                        firmware: None,
                        domains: vec![domain.into()],
                        documents: vec![DocumentReference {
                            digest: AssetDigest::from([3; 32]),
                            roles: vec![DocumentRole::VendorDocumentation],
                            label: "Explicit laboratory declaration".into(),
                            locator: None,
                        }],
                        parts: edition
                            .map(|edition| PartDeclaration {
                                part: StandardPart::Semantics71,
                                edition,
                                publication: "Explicit captured part declaration".into(),
                                sources: vec![AssetDigest::from([3; 32])],
                            })
                            .into_iter()
                            .collect(),
                    },
                }),
            };
            claims.validate(9, "3".parse()?)?;
            let result = super::Planner::new(&EngineeringSettings::default()).compile(
                super::Input {
                    captured_declarations: &claims,
                    declaration: &declared.servers()[0],
                    observation: &actual.servers()[0],
                    domain: "PlantDomain",
                    basis: &basis,
                    originals: &[],
                    prior_work: 0,
                    prior_type_bytes: 0,
                },
                &mut PageBudget::new(1024 * 1024),
                &mut || Ok(()),
            )?;
            let result = serde_json::to_value(result)?;
            assert_eq!(result["profileApplicability"]["status"], expected);
            assert_eq!(result["runtimeQualified"], false);
            assert!(result["logicalNodes"]
                .as_array()
                .ok_or("logical node diagnostics")?
                .iter()
                .all(|node| node["unresolved"] == true));
            for (rules, edition, expected) in [
                (
                    ng_gateway_sdk::engineering::namespaces::PresenceRules::Tr9010Edition1,
                    Edition {
                        major: 2,
                        amendment: 0,
                    },
                    "declaredForRules",
                ),
                (
                    ng_gateway_sdk::engineering::namespaces::PresenceRules::Tr9010Edition1,
                    Edition {
                        major: 2,
                        amendment: 1,
                    },
                    "unqualifiedEdition",
                ),
                (
                    ng_gateway_sdk::engineering::namespaces::PresenceRules::Iec71Amendment2020,
                    Edition {
                        major: 2,
                        amendment: 1,
                    },
                    "declaredForRules",
                ),
                (
                    ng_gateway_sdk::engineering::namespaces::PresenceRules::Iec71Amendment2020,
                    Edition {
                        major: 2,
                        amendment: 0,
                    },
                    "unqualifiedEdition",
                ),
            ] {
                let mut captured = claims.clone();
                let CapturedDeclarations::Published { snapshot } = &mut captured else {
                    return Err("test lost captured contract".into());
                };
                snapshot.contract.domains = vec!["PlantDomain".into()];
                snapshot.contract.parts.push(PartDeclaration {
                    part: StandardPart::Acsi72,
                    edition,
                    publication: "Explicit captured ACSI declaration".into(),
                    sources: vec![AssetDigest::from([3; 32])],
                });
                let mut selected = basis.clone();
                selected.presence_rules = rules;
                captured.validate(9, "3".parse()?)?;
                let result = super::Planner::new(&EngineeringSettings::default()).compile(
                    super::Input {
                        captured_declarations: &captured,
                        declaration: &declared.servers()[0],
                        observation: &actual.servers()[0],
                        domain: "PlantDomain",
                        basis: &selected,
                        originals: &[],
                        prior_work: 0,
                        prior_type_bytes: 0,
                    },
                    &mut PageBudget::new(1024 * 1024),
                    &mut || Ok(()),
                )?;
                let result = serde_json::to_value(result)?;
                assert_eq!(result["presenceApplicability"]["status"], expected);
                assert_eq!(
                    result["presenceApplicability"]["edition"]["amendment"],
                    edition.amendment
                );
                assert_eq!(result["runtimeQualified"], false);
            }
        }
        Ok(())
    }
}
