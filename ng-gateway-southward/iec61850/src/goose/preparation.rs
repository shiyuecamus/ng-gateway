//! Host-admitted source engineering qualification before native capture or publication.

use super::catalog::{Bounds, Catalog, Reference, Wire, WireSelection};
use crate::config::config_error;
use ng_engineering_iec61850::{
    model,
    standard::{StandardOriginal, StandardOwnerInput, StandardOwners},
    Documentary,
};
use ng_gateway_sdk::{
    engineering::{
        declarations::{Edition, StandardPart},
        namespaces::{MappingPrimitive, NamespaceBasis, NamespaceRules, PresenceRules},
        AssetDigest, Compilation, CompilationOutput, CompilationValue, CompileContext, Compiled,
        DeclarationSource, NsdRole, Originals, Provenance, ReadContext,
    },
    error::{DriverError, DriverResult},
};
use ng_proto_iec61850::{
    engineering::GooseSecurity,
    nsd::{
        namespace::Rules,
        presence::RuleSet,
        qualification::DeviceInput,
        set::{Limits, MappingPrimitive as Primitive, NamespaceSet, ServiceBinding},
        Document,
    },
};
use std::{mem::size_of, sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

/// No serialized member/type/qualification booleans enter this source preparation operation.
pub struct Request {
    /// Exact paired immutable source selection.
    pub source: Reference,
    /// Exact pinned data/service/applicability originals under the selected inspected rules.
    pub namespaces: NamespaceBasis,
}

struct Original {
    digest: AssetDigest,
    document: Arc<Compiled<Document>>,
}

/// Closed engineering result. Physical clock/domain and complete point publication stay separate.
pub struct PreparedSource {
    catalogue: Arc<CompilationOutput>,
    _originals: Vec<Original>,
    /// Every complete actual namespace scope was assessed under the captured rule applicability.
    scopes: usize,
}

impl PreparedSource {
    /// Revalidate every exact original, including captured declarations and supporting files.
    pub(super) async fn verify_originals(
        &self,
        originals: &dyn Originals,
        read: ReadContext,
    ) -> DriverResult<()> {
        let source = self
            .catalogue
            .value::<Catalog>()
            .ok_or_else(|| config_error("foreign retained source catalogue"))?;
        let reference = source.view()?.reference;
        for digest in std::iter::once(reference.declaration.digest)
            .chain(self._originals.iter().map(|original| original.digest))
        {
            let actual = originals.read(digest, read.clone()).await?;
            if actual.digest != digest
                || (digest == reference.declaration.digest
                    && !matches!(actual.provenance(), Provenance::Scl { .. }))
                || (digest != reference.declaration.digest
                    && !matches!(actual.provenance(), Provenance::Nsd { .. }))
            {
                return Err(config_error(
                    "GOOSE original identity changed during verification",
                ));
            }
        }
        let observed = originals
            .model_input(reference.observation.digest, read)
            .await?;
        observed
            .declarations
            .validate(observed.source.provenance())?;
        if observed.source.digest != reference.observation.digest
            || !matches!(observed.source.provenance(), Provenance::Mms { .. })
        {
            return Err(config_error(
                "GOOSE captured original changed during verification",
            ));
        }
        Ok(())
    }
    /// Rebuild verified originals and retain one absolute authority throughout source compilation.
    pub async fn compile(
        request: Request,
        originals: &dyn Originals,
        bounds: Bounds,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> DriverResult<Arc<CompilationOutput>> {
        validate_basis(&request)?;
        let catalogue =
            Catalog::compile(request.source, originals, bounds, deadline, cancel.clone()).await?;
        let source = catalogue
            .value::<Catalog>()
            .ok_or_else(|| config_error("source preparation has a foreign catalogue"))?;
        let view = source.view()?;
        let DeclarationSource::Published { contract, .. } = view.declarations else {
            return Err(config_error(
                "GOOSE source qualification requires exact capture-time part declarations",
            ));
        };
        if !contract
            .model()
            .domains
            .iter()
            .any(|domain| domain == &view.reference.domain)
        {
            return Err(config_error(
                "GOOSE qualification domain contradicts captured scope",
            ));
        }
        for required in [
            StandardPart::Scl6,
            StandardPart::Semantics71,
            StandardPart::Acsi72,
            StandardPart::DataClasses73,
            StandardPart::LogicalNodes74,
            StandardPart::Mapping81,
        ] {
            let part = contract
                .model()
                .parts
                .iter()
                .find(|part| part.part == required)
                .ok_or_else(|| {
                    config_error(format!("GOOSE qualification lacks captured {required:?}"))
                })?;
            let expected = Edition {
                major: 2,
                amendment: u16::from(
                    required == StandardPart::Acsi72
                        && request.namespaces.presence_rules == PresenceRules::Iec71Amendment2020,
                ),
            };
            if matches!(
                required,
                StandardPart::Semantics71 | StandardPart::Acsi72 | StandardPart::Mapping81
            ) && part.edition != expected
            {
                return Err(config_error(format!(
                    "GOOSE rule implementation is unestablished for {required:?} edition {}.{}",
                    part.edition.major, part.edition.amendment
                )));
            }
        }
        if view.control.security != Some(GooseSecurity::None)
            || view.control.fixed_offsets != Some(false)
        {
            return Err(config_error("GOOSE preparation requires explicit ordinary unsigned non-fixed-offset source evidence"));
        }
        let read = ReadContext {
            deadline,
            cancel: cancel.clone(),
            max_bytes: bounds.max_original_bytes,
            max_model_bytes: bounds.max_graph_bytes,
        };
        for declaration in &contract.model().substitution {
            let original = originals.read(declaration.source, read.clone()).await?;
            if original.digest != declaration.source
                || !matches!(original.provenance(), Provenance::Document)
            {
                return Err(config_error(
                    "captured PICS assertion has a foreign supporting original role/digest",
                ));
            }
        }
        let mut owners = Vec::new();
        for (digest, role) in request
            .namespaces
            .data
            .iter()
            .copied()
            .map(|digest| (digest, NsdRole::Data))
            .chain(request.namespaces.services.iter().flat_map(|binding| {
                [
                    (binding.service, NsdRole::Service),
                    (binding.applicability, NsdRole::Applicability),
                ]
            }))
        {
            if owners.iter().any(|value: &Original| value.digest == digest) {
                continue;
            }
            let source = originals.model_input(digest, read.clone()).await?;
            source.declarations.validate(source.source.provenance())?;
            if source.source.digest != digest
                || !matches!(source.source.provenance(),Provenance::Nsd {identity,..} if identity.role()==role)
            {
                return Err(config_error("GOOSE namespace original role/digest differs"));
            }
            owners
                .try_reserve(1)
                .map_err(|_| DriverError::ResourceExhausted {
                    resource: "GOOSE namespace owner references".into(),
                })?;
            owners.push(Original {
                digest,
                document: model::compile(originals, source, bounds.max_work, &read).await?,
            });
        }
        originals
            .compile(
                Box::new(Job {
                    catalogue,
                    originals: owners,
                    basis: request.namespaces,
                    bounds,
                }),
                deadline,
                cancel,
            )
            .await
    }

    /// Construct the exact raw source only while retaining the actual engineering proof and originals.
    /// The source group must additionally bind physical/interface clock, operator domain and publication.
    pub fn wire(owner: Arc<CompilationOutput>, selection: WireSelection) -> DriverResult<Wire> {
        let prepared = owner
            .value::<Self>()
            .ok_or_else(|| config_error("foreign GOOSE source preparation"))?;
        let wire = Wire::compile(Arc::clone(&prepared.catalogue), selection)?;
        Ok(wire.retain_qualification(owner))
    }

    /// Source diagnostics expose counts, never a mutable qualification flag or detachable owners.
    pub fn scope_count(&self) -> usize {
        self.scopes
    }
}

struct Job {
    catalogue: Arc<CompilationOutput>,
    originals: Vec<Original>,
    basis: NamespaceBasis,
    bounds: Bounds,
}

impl Compilation for Job {
    fn max_bytes(&self) -> usize {
        self.bounds.max_catalog_bytes
    }
    fn max_work(&self) -> usize {
        self.bounds.max_work
    }
    fn execute(self: Box<Self>, context: CompileContext<'_>) -> DriverResult<CompilationValue> {
        context.check()?;
        let Self {
            catalogue,
            originals,
            basis,
            bounds,
        } = *self;
        let source = catalogue
            .value::<Catalog>()
            .ok_or_else(|| config_error("lost source catalogue"))?;
        let view = source.view()?;
        let (declared, observed) = source.models();
        let declared = declared
            .servers()
            .get(view.reference.declaration.server)
            .ok_or_else(|| config_error("lost declared server"))?;
        let observed = observed
            .servers()
            .get(view.reference.observation.server)
            .ok_or_else(|| config_error("lost observed server"))?;
        let DeclarationSource::Published { contract, .. } = view.declarations else {
            return Err(config_error("lost captured documentary contract"));
        };
        let documentary = Documentary::compile(
            contract.model(),
            &view.reference.domain,
            context.max_bytes,
            context.max_work,
            &mut || context.check(),
        )?;
        let work = context
            .max_work
            .checked_sub(source.work_used().saturating_add(documentary.work_used()))
            .filter(|value| *value > 0)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "joined GOOSE source qualification work".into(),
            })?;
        let references = basis
            .data
            .len()
            .checked_mul(size_of::<&Document>())
            .and_then(|bytes| {
                bytes.checked_add(
                    basis.services.len()
                        * (size_of::<ServiceBinding<'_>>()
                            + size_of::<Vec<Primitive>>()
                            + 2 * size_of::<Primitive>()),
                )
            })
            .and_then(|bytes| {
                bytes.checked_add(basis.data.len() * size_of::<StandardOriginal<'_>>())
            })
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "GOOSE namespace reference staging".into(),
            })?;
        let fixed = size_of::<PreparedSource>()
            + size_of::<Job>()
            + originals.capacity() * size_of::<Original>()
            + basis.data.capacity() * size_of::<AssetDigest>()
            + basis.services.capacity()
                * size_of::<ng_gateway_sdk::engineering::namespaces::NamespaceService>()
            + basis
                .services
                .iter()
                .map(|value| value.primitives.capacity() * size_of::<MappingPrimitive>())
                .sum::<usize>()
            + references
            + documentary.reserved_bytes()
            + 1024;
        let bytes = context
            .max_bytes
            .checked_sub(fixed)
            .filter(|value| *value > 0)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "GOOSE qualification fixed storage".into(),
            })?;
        let find = |digest| {
            originals
                .iter()
                .find(|original| original.digest == digest)
                .ok_or_else(|| config_error("namespace owner disappeared"))
        };
        let data = basis
            .data
            .iter()
            .map(|digest| find(*digest).map(|value| value.document.model()))
            .collect::<DriverResult<Vec<_>>>()?;
        let primitives = basis
            .services
            .iter()
            .map(|binding| {
                binding
                    .primitives
                    .iter()
                    .map(|value| match value {
                        MappingPrimitive::Octet6 => Primitive::Octet6,
                        MappingPrimitive::Octet16 => Primitive::Octet16,
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let services = basis
            .services
            .iter()
            .zip(&primitives)
            .map(|(binding, primitives)| {
                Ok(ServiceBinding {
                    service: find(binding.service)?.document.model(),
                    applicability: find(binding.applicability)?.document.model(),
                    data: find(binding.data)?
                        .document
                        .model()
                        .identity()
                        .component()
                        .ok_or_else(|| config_error("namespace data identity missing"))?,
                    primitives,
                })
            })
            .collect::<DriverResult<Vec<_>>>()?;
        let limits = Limits {
            max_bytes: bytes,
            max_work: work,
            max_depth: bounds.max_depth,
            ..Limits::default()
        };
        let mut checkpoint = || {
            context
                .check()
                .map_err(|_| ng_proto_iec61850::nsd::Error::Cancelled)
        };
        let set = NamespaceSet::resolve(data.iter().copied(), services, limits, &mut checkpoint)
            .map_err(|error| {
                context
                    .check()
                    .err()
                    .unwrap_or_else(|| namespace_error(error))
            })?;
        let remaining = work
            .checked_sub(set.construction_work())
            .filter(|value| *value > 0)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "GOOSE namespace construction work".into(),
            })?;
        let namespace_rules = match basis.rules {
            NamespaceRules::Iec71Edition2 => Rules::Iec71Edition2,
        };
        let presence_rules = match basis.presence_rules {
            PresenceRules::Tr9010Edition1 => RuleSet::Tr9010Edition1,
            PresenceRules::Iec71Amendment2020 => RuleSet::Iec71Amendment2020,
        };
        let result = set
            .qualify_logical_device(
                DeviceInput {
                    mapping: documentary.mapping(),
                    substitution: documentary.substitution(),
                    declaration: declared,
                    observation: observed,
                    domain: &view.reference.domain,
                    rules: namespace_rules,
                    actual_rules: Some(namespace_rules),
                    presence_rules,
                },
                Limits {
                    max_work: remaining,
                    ..limits
                },
                &mut checkpoint,
            )
            .map_err(|error| {
                context.check().err().unwrap_or_else(|| match error {
                    ng_proto_iec61850::nsd::qualification::QualificationError::Namespace(error) => {
                        namespace_error(error)
                    }
                    ng_proto_iec61850::nsd::qualification::QualificationError::Model(error) => {
                        match error {
                            ng_proto_iec61850::error::ProtocolError::LimitExceeded { .. }
                            | ng_proto_iec61850::error::ProtocolError::AllocationFailed => {
                                DriverError::ResourceExhausted {
                                    resource: error.to_string(),
                                }
                            }
                            _ => config_error(error.to_string()),
                        }
                    }
                })
            })?;
        if result.conflict() {
            return Err(config_error(
                "GOOSE complete source type/namespace/original qualification conflicts",
            ));
        }
        if result.unresolved() {
            return Err(config_error(
                "GOOSE complete namespace/type/presence qualification remains unestablished",
            ));
        }
        // Source qualification and standard ownership share one construction envelope.
        // A complete private model is useful diagnostic evidence but cannot admit native capture.
        let selected = basis
            .data
            .iter()
            .zip(&data)
            .map(|(digest, document)| StandardOriginal {
                digest: *digest,
                document,
            })
            .collect::<Vec<_>>();
        let owner_bytes = bytes
            .checked_sub(result.reserved_bytes)
            .and_then(|bytes| bytes.checked_add(set.reserved_bytes()))
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "joined GOOSE standard owner bytes".into(),
            })?;
        let owner_work = remaining.checked_sub(result.work_used).ok_or_else(|| {
            DriverError::ResourceExhausted {
                resource: "joined GOOSE standard owner work".into(),
            }
        })?;
        let owners = StandardOwners::try_from(StandardOwnerInput {
            documentary: &documentary,
            originals: &selected,
            maximum_bytes: owner_bytes,
            maximum_work: owner_work,
            checkpoint: &mut || context.check(),
        })?;
        let assessment = owners
            .assess(
                &set,
                &result,
                Limits {
                    max_bytes: owner_bytes,
                    max_work: owner_work,
                    ..limits
                },
                &mut checkpoint,
            )
            .map_err(|error| {
                context
                    .check()
                    .err()
                    .unwrap_or_else(|| namespace_error(error))
            })?;
        if assessment.assessment.conflict() {
            return Err(config_error(
                "GOOSE standard modelling original ownership conflicts",
            ));
        }
        if assessment.assessment.unresolved() {
            return Err(config_error(
                "GOOSE standard modelling original ownership remains unestablished",
            ));
        }
        let scopes = result.observations().len();
        let assessment_bytes = assessment
            .reserved_bytes
            .checked_sub(set.reserved_bytes())
            .ok_or_else(|| config_error("standard assessment lost shared namespace reservation"))?;
        let retained_bytes = fixed
            .checked_add(result.reserved_bytes)
            .and_then(|bytes| bytes.checked_add(assessment_bytes))
            .filter(|value| *value <= context.max_bytes)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "complete GOOSE qualification retention".into(),
            })?;
        context.check()?;
        Ok(CompilationValue {
            value: Box::new(PreparedSource {
                catalogue,
                _originals: originals,
                scopes,
            }),
            retained_bytes,
        })
    }
}

fn validate_basis(request: &Request) -> DriverResult<()> {
    request
        .namespaces
        .validate(
            request.source.declaration.digest,
            request.source.observation.digest,
        )
        .map_err(config_error)?;
    if request.namespaces.data.is_empty() {
        return Err(config_error(
            "GOOSE preparation requires an explicit namespace basis",
        ));
    }
    Ok(())
}
fn namespace_error(error: ng_proto_iec61850::nsd::Error) -> DriverError {
    match error {
        ng_proto_iec61850::nsd::Error::Capacity { .. } => DriverError::ResourceExhausted {
            resource: error.to_string(),
        },
        _ => config_error(error.to_string()),
    }
}
