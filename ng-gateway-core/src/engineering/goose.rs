//! Source preflight uses admitted immutable graphs; profile/runtime authority stays separate.

use super::view::PageBudget;
use ng_engineering_iec61850::{Applicability, ApplicabilityInput};
use ng_gateway_error::engineering::EngineeringError;
use ng_gateway_models::{
    domain::{
        engineering::{AssetInfo, AssetSource, ComparisonStatus},
        engineering_goose::{
            AddressParameter, CapturedDomainApplicability, Member, MemberType, Network,
            Requirement, Security, SourcePlan, SourceRequest, TypeComponent, TypeRelationship,
        },
        ied_contract::CapturedDeclarations,
    },
    settings::EngineeringSettings,
};
use ng_proto_iec61850::{
    engineering::{
        subscription::{Limits, Plan, Selection},
        GooseSecurity, MmsScalar, Model,
    },
    error::ProtocolError,
    mms::model::{Limits as TypeLimits, Shape},
};
use std::mem::size_of;

/// One canonical protocol relationship conversion serves selected and complete source types.
pub(super) struct RelationshipEvidence(
    pub ng_proto_iec61850::engineering::subscription::Relationship,
);

impl From<RelationshipEvidence> for TypeRelationship {
    fn from(value: RelationshipEvidence) -> Self {
        Self {
            status: match value.0.status {
                ng_proto_iec61850::engineering::comparison::Status::Agreement => {
                    ComparisonStatus::Agreement
                }
                ng_proto_iec61850::engineering::comparison::Status::Conflict => {
                    ComparisonStatus::Conflict
                }
                ng_proto_iec61850::engineering::comparison::Status::DeclaredOnly => {
                    ComparisonStatus::DeclaredOnly
                }
                ng_proto_iec61850::engineering::comparison::Status::ObservedOnly => {
                    ComparisonStatus::ObservedOnly
                }
                ng_proto_iec61850::engineering::comparison::Status::Unknown => {
                    ComparisonStatus::Unknown
                }
            },
            checked: value.0.checked,
            unknown: value.0.unknown,
        }
    }
}

/// Both owners are retained and charged by the joined host job through result construction.
pub(super) struct Input<'a> {
    /// Digest-validated capture-time declarations; the current channel contract is never queried.
    pub captured_declarations: CapturedDeclarations,
    /// Exact admitted immutable data/service/application originals retained by the host job.
    pub namespaces: Vec<NamespaceOriginal<'a>>,
    /// Complete admitted SCL graph selected by its original-byte digest.
    pub declaration: &'a Model,
    /// Committed provenance, validated independently from graph contents.
    pub declaration_info: AssetInfo,
    /// Complete admitted graph reconstructed from captured MMS wire responses.
    pub observation: &'a Model,
    /// Host-issued capture interval, revision and association provenance.
    pub observation_info: AssetInfo,
}

/// An original graph and durable provenance must agree before namespace compilation.
pub(super) struct NamespaceOriginal<'a> {
    pub model: &'a ng_proto_iec61850::nsd::Document,
    pub info: &'a AssetInfo,
}

/// Complete type scratch and response ownership use independent configured byte admissions.
pub(super) struct Planner<'a> {
    /// Actual host startup policy, never a remote source's requested quota.
    settings: &'a EngineeringSettings,
}

impl<'a> Planner<'a> {
    /// Bind actual startup quotas, rather than deriving them from source declarations.
    pub fn new(settings: &'a EngineeringSettings) -> Self {
        Self { settings }
    }

    /// Reject unbounded/implicit selections before loading either admitted model.
    pub fn validate(request: &SourceRequest) -> Result<(), EngineeringError> {
        request
            .namespaces
            .validate(request.declaration.digest, request.observation.digest)
            .map_err(invalid)?;
        if request.declaration.digest == request.observation.digest {
            return Err(invalid(
                "GOOSE source requires separate declaration and observation assets",
            ));
        }
        for text in [
            &request.domain,
            &request.control,
            &request.access_point,
            &request.subnetwork,
        ] {
            if text.is_empty()
                || text.len() > 255
                || !text.is_ascii()
                || text.bytes().any(|byte| byte.is_ascii_control())
            {
                return Err(invalid(
                    "GOOSE source requires exact bounded domain/control/AP/subnetwork selections",
                ));
            }
        }
        Ok(())
    }

    /// Reject role substitution even if a supporting document has a valid content digest.
    pub fn validate_sources(
        declaration: &AssetInfo,
        observation: &AssetInfo,
    ) -> Result<(), EngineeringError> {
        declaration.source.validate()?;
        observation.source.validate()?;
        if !matches!(declaration.source, AssetSource::Scl { .. })
            || !matches!(observation.source, AssetSource::Mms { .. })
        {
            return Err(invalid(
                "GOOSE source requires SCL and host-captured MMS source roles",
            ));
        }
        Ok(())
    }

    /// Compile every ordered type and construct a bounded, source-bound diagnostic result.
    pub fn compile(
        &self,
        input: Input<'_>,
        request: SourceRequest,
        checkpoint: &mut dyn FnMut() -> Result<(), ProtocolError>,
    ) -> Result<SourcePlan, EngineeringError> {
        Self::validate(&request)?;
        Self::validate_sources(&input.declaration_info, &input.observation_info)?;
        if request.declaration.digest != input.declaration_info.digest
            || request.observation.digest != input.observation_info.digest
        {
            return Err(EngineeringError::Integrity(
                "GOOSE source plan digest mismatch",
            ));
        }
        checkpoint().map_err(protocol_error)?;
        let AssetSource::Mms {
            channel_id,
            configuration_revision,
            declarations,
            ..
        } = &input.observation_info.source
        else {
            return Err(EngineeringError::Integrity("GOOSE observation provenance"));
        };
        input
            .captured_declarations
            .validate(*channel_id, *configuration_revision)
            .map_err(|_| EngineeringError::Integrity("GOOSE captured declaration identity"))?;
        if ng_gateway_sdk::engineering::CapturedDeclarationProvenance::try_from(
            super::capture::DeclarationFacts(&input.captured_declarations),
        )? != *declarations
        {
            return Err(EngineeringError::Integrity(
                "GOOSE captured declaration digest",
            ));
        }
        let documentary_bytes = serde_json::to_vec(&input.captured_declarations)
            .map_err(|_| EngineeringError::Integrity("GOOSE captured declaration encoding"))?
            .len();
        let documentary_charge =
            documentary_bytes
                .checked_mul(2)
                .ok_or(EngineeringError::Capacity(
                    "GOOSE captured declaration bytes",
                ))?;
        let mut available_work = self
            .settings
            .max_source_work
            .checked_sub(documentary_bytes)
            .filter(|remaining| *remaining > 0)
            .ok_or(EngineeringError::Capacity(
                "GOOSE captured declaration work",
            ))?;
        let captured_domain_applicability = match &input.captured_declarations {
            CapturedDeclarations::Unrecorded {} => CapturedDomainApplicability::Unrecorded,
            CapturedDeclarations::Published { snapshot } => {
                if snapshot
                    .contract
                    .domains
                    .iter()
                    .any(|domain| domain == &request.domain)
                {
                    CapturedDomainApplicability::Declared
                } else {
                    CapturedDomainApplicability::NotDeclared
                }
            }
        };
        let mut available_bytes = self
            .settings
            .max_source_bytes
            .checked_sub(documentary_charge)
            .filter(|remaining| *remaining > 0)
            .ok_or(EngineeringError::Capacity(
                "GOOSE captured declaration output",
            ))?;
        let declaration = input
            .declaration
            .servers()
            .get(request.declaration.server)
            .ok_or_else(|| invalid("GOOSE declared server ordinal is out of range"))?;
        let observation = input
            .observation
            .servers()
            .get(request.observation.server)
            .ok_or_else(|| invalid("GOOSE observed server ordinal is out of range"))?;
        let mut applicability_bytes = 0;
        let mut applicability_work = 0;
        let mapping = match &input.captured_declarations {
            CapturedDeclarations::Published { snapshot }
                if snapshot
                    .contract
                    .domains
                    .iter()
                    .any(|domain| domain == &request.domain) =>
            {
                let mut interruption = None;
                let applicability = Applicability::try_from(ApplicabilityInput {
                    contract: &snapshot.contract,
                    maximum_bytes: available_bytes,
                    maximum_work: available_work,
                    checkpoint: &mut || {
                        checkpoint().map_err(|error| {
                            interruption = Some(protocol_error(error));
                            ng_gateway_sdk::error::DriverError::ServiceUnavailable
                        })
                    },
                })
                .map_err(|error| {
                    interruption.take().unwrap_or_else(|| {
                        match ng_gateway_sdk::error::DriverError::from(error) {
                            ng_gateway_sdk::error::DriverError::ResourceExhausted { .. } => {
                                EngineeringError::Capacity(
                                    "GOOSE preflight documentary applicability",
                                )
                            }
                            error => invalid(&error.to_string()),
                        }
                    })
                })?;
                applicability_bytes = applicability.reserved_bytes();
                applicability_work = applicability.work_used();
                available_bytes = available_bytes
                    .checked_sub(applicability_bytes)
                    .filter(|bytes| *bytes > 0)
                    .ok_or(EngineeringError::Capacity(
                        "GOOSE preflight documentary scratch",
                    ))?;
                available_work = available_work
                    .checked_sub(applicability_work)
                    .filter(|work| *work > 0)
                    .ok_or(EngineeringError::Capacity(
                        "GOOSE preflight documentary work",
                    ))?;
                applicability
                    .mapping(&request.domain)
                    .map_err(|error| invalid(&error.to_string()))?
            }
            _ => None,
        };
        let mut type_charge = 0;
        let plan = Plan::compile(
            declaration,
            observation,
            Selection {
                domain: &request.domain,
                control: &request.control,
                access_point: &request.access_point,
                subnetwork: &request.subnetwork,
            },
            mapping,
            Limits {
                max_work: available_work,
                types: TypeLimits {
                    max_depth: 64,
                    max_array_elements: u32::MAX,
                    max_bytes: available_bytes,
                },
            },
            &mut type_charge,
            checkpoint,
        )
        .map_err(protocol_error)?;
        let mut budget = PageBudget::new(self.settings.max_source_bytes);
        budget.charge(documentary_charge)?;
        budget.charge(applicability_bytes)?;
        let namespaces = super::namespace::Planner::new(self.settings).compile(
            super::namespace::Input {
                captured_declarations: &input.captured_declarations,
                declaration,
                observation,
                domain: &request.domain,
                basis: &request.namespaces,
                originals: &input.namespaces,
                prior_work: plan
                    .work_used
                    .saturating_add(documentary_bytes)
                    .saturating_add(applicability_work),
                prior_type_bytes: type_charge.saturating_add(documentary_charge),
            },
            &mut budget,
            checkpoint,
        )?;
        budget.charge(4096 + size_of::<SourcePlan>())?;
        for info in [&input.declaration_info, &input.observation_info] {
            budget.charge_text(&info.imported_by)?;
        }
        for text in [
            &request.domain,
            &request.control,
            &request.access_point,
            &request.subnetwork,
        ] {
            budget.charge_text(text)?;
        }
        budget.charge(
            plan.members
                .len()
                .checked_mul(size_of::<Member>() + 256)
                .ok_or(EngineeringError::Capacity(
                    "GOOSE member output charge overflow",
                ))?,
        )?;
        let mut members = Vec::new();
        members
            .try_reserve_exact(plan.members.len())
            .map_err(|_| EngineeringError::Capacity("GOOSE member output allocation"))?;
        for (member_index, ((member, shape), relationship)) in plan
            .observation
            .members
            .iter()
            .zip(&plan.members)
            .zip(&plan.relationships)
            .enumerate()
        {
            checkpoint().map_err(protocol_error)?;
            if !matches!(
                relationship.status,
                ng_proto_iec61850::engineering::comparison::Status::Agreement
                    | ng_proto_iec61850::engineering::comparison::Status::Unknown
            ) {
                return Err(EngineeringError::Integrity(
                    "conflicting or absent compiled source type relationship",
                ));
            }
            members.push(Member {
                member_index,
                variable: budget.native_variable(&member.variable)?,
                value_type: value_type(shape, &mut budget, checkpoint, 0)?,
                type_relationship: RelationshipEvidence(*relationship).into(),
            });
        }
        budget.charge(
            plan.address
                .parameters
                .len()
                .checked_mul(size_of::<AddressParameter>() + 128)
                .ok_or(EngineeringError::Capacity(
                    "GOOSE address output charge overflow",
                ))?,
        )?;
        let mut address_parameters = Vec::new();
        address_parameters
            .try_reserve_exact(plan.address.parameters.len())
            .map_err(|_| EngineeringError::Capacity("GOOSE address output allocation"))?;
        for parameter in &plan.address.parameters {
            checkpoint().map_err(protocol_error)?;
            address_parameters.push(AddressParameter {
                kind: budget.text(&parameter.kind)?,
                value: budget.text(&parameter.value)?,
            });
        }
        let mut unresolved_requirements = vec![
            Requirement::ProfileAndEdition,
            Requirement::NamespaceAndServices,
            Requirement::SimulationDomain,
            Requirement::NativeIdentityAndClock,
            Requirement::SecurityPolicy,
            Requirement::RuntimePublication,
        ];
        if plan
            .relationships
            .iter()
            .any(|relationship| relationship.unknown != 0)
        {
            unresolved_requirements.insert(0, Requirement::DeclaredTypeRelationship);
        }
        let result = SourcePlan {
            captured_declarations: input.captured_declarations,
            captured_domain_applicability,
            namespaces,
            declaration: input.declaration_info,
            observation: input.observation_info,
            selection: request,
            data_set: budget.text(&plan.declaration.name)?,
            goose_id: budget.text(&plan.control.go_id)?,
            configuration_revision: plan.control.conf_rev.ok_or(EngineeringError::Integrity(
                "compiled GOOSE plan lost ConfRev",
            ))?,
            security: plan.control.security.map(|security| match security {
                GooseSecurity::None => Security::None,
                GooseSecurity::Signature => Security::Signature,
                GooseSecurity::SignatureAndEncryption => Security::SignatureAndEncryption,
            }),
            fixed_offsets: plan.control.fixed_offsets,
            address_parameters,
            network: Network {
                destination: plan.network.destination,
                app_id: plan.network.app_id,
                vlan_id: plan.network.vlan_id,
                vlan_priority: plan.network.vlan_priority,
            },
            minimum_time_ms: plan
                .address
                .minimum_time_ms
                .as_deref()
                .map(|text| budget.text(text))
                .transpose()?,
            maximum_time_ms: plan
                .address
                .maximum_time_ms
                .as_deref()
                .map(|text| budget.text(text))
                .transpose()?,
            members,
            unresolved_requirements,
        };
        checkpoint().map_err(protocol_error)?;
        Ok(result)
    }
}

/// Convert complete protocol types at the actual DTO boundary, with per-node cancellation.
fn value_type(
    shape: &Shape,
    budget: &mut PageBudget,
    checkpoint: &mut dyn FnMut() -> Result<(), ProtocolError>,
    depth: usize,
) -> Result<MemberType, EngineeringError> {
    checkpoint().map_err(protocol_error)?;
    if depth > 64 {
        return Err(EngineeringError::Integrity("GOOSE output type depth"));
    }
    budget.charge(size_of::<MemberType>() + 256)?;
    let scalar = match shape {
        Shape::Array { count, element } => {
            return Ok(MemberType::Array {
                count: *count,
                element: Box::new(value_type(element, budget, checkpoint, depth + 1)?),
            })
        }
        Shape::Structure(fields) => {
            budget.charge(
                fields
                    .len()
                    .checked_mul(size_of::<TypeComponent>() + 128)
                    .ok_or(EngineeringError::Capacity(
                        "GOOSE component output charge overflow",
                    ))?,
            )?;
            let mut components = Vec::new();
            components
                .try_reserve_exact(fields.len())
                .map_err(|_| EngineeringError::Capacity("GOOSE component output allocation"))?;
            for (name, field) in fields {
                checkpoint().map_err(protocol_error)?;
                components.push(TypeComponent {
                    name: name.as_deref().map(|text| budget.text(text)).transpose()?,
                    value_type: value_type(field, budget, checkpoint, depth + 1)?,
                });
            }
            return Ok(MemberType::Structure { components });
        }
        _ => MmsScalar::try_from(shape).map_err(protocol_error)?,
    };
    Ok(MemberType::Primitive {
        specification: budget.observed_type(scalar)?,
    })
}

/// Preserve typed caller interruption and quota semantics at the actual host boundary.
fn protocol_error(error: ProtocolError) -> EngineeringError {
    match error {
        ProtocolError::Cancelled => EngineeringError::Stopping,
        ProtocolError::DeadlineExceeded => EngineeringError::Deadline,
        ProtocolError::LimitExceeded { .. } | ProtocolError::AllocationFailed => {
            EngineeringError::Capacity("GOOSE source construction work/type bytes")
        }
        other => EngineeringError::InvalidInput(other.to_string()),
    }
}

/// Invalid selection is client input, rather than a live connectivity failure.
fn invalid(reason: &str) -> EngineeringError {
    EngineeringError::InvalidInput(reason.into())
}
