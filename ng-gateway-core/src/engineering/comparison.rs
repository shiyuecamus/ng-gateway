//! Immutable two-source diagnostics share native presentation and host output admission.

use super::{
    quota_meter::{ComparisonRefusal, EngineeringQuotaMeter},
    view::PageBudget,
};
use ng_engineering_iec61850::{Applicability, ApplicabilityError, ApplicabilityInput};
use ng_gateway_domain::{
    domain::engineering::{
        AssetInfo, AssetSource, ComparisonEvidence, ComparisonFinding, ComparisonLocation,
        ComparisonPage, ComparisonReason, ComparisonReportOptions, ComparisonReportTriggers,
        ComparisonRequest, ComparisonStatus, ComparisonSummary, ReportDataSetView, ReportKind,
    },
    error::engineering::EngineeringError,
    settings::EngineeringSettings,
};
use ng_gateway_sdk::engineering::{CapturedDeclarationProvenance, DeclarationSource};
use ng_proto_iec61850::engineering::{
    comparison::{Comparison, Error, Evidence, Input, Limit, Limits, Reason, Status},
    DataNode, FunctionalConstraint, Model, NodeKind, ReportControl, ValueKind,
};
use std::{collections::BTreeSet, mem::size_of};

/// Both immutable graphs remain retained by the enclosing blocking job.
pub(super) struct Sources<'a> {
    pub declaration: &'a Model,
    pub declaration_info: AssetInfo,
    pub observation: &'a Model,
    pub observation_info: AssetInfo,
    /// Verified historical snapshot retains its host byte admission through the CPU job.
    pub declarations: &'a DeclarationSource,
}

/// Configured descriptor/work scratch admission and separately bounded DTO output.
pub(super) struct Comparer<'a> {
    settings: &'a EngineeringSettings,
    quota: &'a EngineeringQuotaMeter,
}

impl<'a> Comparer<'a> {
    pub fn new(settings: &'a EngineeringSettings, quota: &'a EngineeringQuotaMeter) -> Self {
        Self { settings, quota }
    }

    fn refuse(&self, reason: ComparisonRefusal) -> EngineeringError {
        self.quota.refuse_comparison(reason);
        EngineeringError::Capacity(match reason {
            ComparisonRefusal::Descriptors => {
                "comparison descriptors (general.engineering.max_comparison_items)"
            }
            ComparisonRefusal::ScratchBytes => {
                "comparison scratch bytes (general.engineering.max_comparison_bytes)"
            }
            ComparisonRefusal::Work => "comparison work (general.engineering.max_comparison_work)",
        })
    }

    /// The following phase needs a nonempty portion of the original job allowance.
    fn remaining(
        &self,
        capacity: usize,
        used: usize,
        reason: ComparisonRefusal,
    ) -> Result<usize, EngineeringError> {
        capacity
            .checked_sub(used)
            .filter(|remaining| *remaining > 0)
            .ok_or_else(|| self.refuse(reason))
    }

    /// Report caller retirement without entering a capacity refusal lane.
    fn checkpoint_error(error: Error) -> EngineeringError {
        match error {
            Error::Cancelled => EngineeringError::Stopping,
            Error::Deadline => EngineeringError::Deadline,
            _ => EngineeringError::Integrity("comparison checkpoint contract"),
        }
    }

    /// Validate before loading either resident model; no silent role or domain substitution.
    pub fn validate(
        request: &ComparisonRequest,
        maximum_page: usize,
    ) -> Result<(), EngineeringError> {
        if request.limit == 0
            || request.limit > maximum_page
            || request.domains.is_empty()
            || request.domains.len() > 256
            || request.statuses.len() > 5
            || request.declaration.digest == request.observation.digest
        {
            return Err(invalid(
                "comparison sources, scope or page exceeds its bounds",
            ));
        }
        let mut names = BTreeSet::new();
        for name in &request.domains {
            if name.is_empty()
                || name.len() > 255
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || !names.insert(name)
            {
                return Err(invalid("comparison requires unique exact native domains"));
            }
        }
        for (index, status) in request.statuses.iter().enumerate() {
            if request.statuses[..index].contains(status) {
                return Err(invalid("comparison status filters must be unique"));
            }
        }
        Ok(())
    }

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
                "comparison requires an SCL declaration and a host-captured MMS observation",
            ));
        }
        Ok(())
    }

    pub fn page(
        &self,
        sources: Sources<'_>,
        request: ComparisonRequest,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<ComparisonPage, EngineeringError> {
        Self::validate(&request, self.settings.max_preview_page)?;
        Self::validate_sources(&sources.declaration_info, &sources.observation_info)?;
        if request.declaration.digest != sources.declaration_info.digest
            || request.observation.digest != sources.observation_info.digest
        {
            return Err(EngineeringError::Integrity(
                "comparison source digest mismatch",
            ));
        }
        let contract = match (&sources.observation_info.source, sources.declarations) {
            (
                AssetSource::Mms {
                    declarations: CapturedDeclarationProvenance::Unrecorded {},
                    ..
                },
                DeclarationSource::Unrecorded,
            ) => None,
            (
                AssetSource::Mms {
                    declarations: CapturedDeclarationProvenance::Published { snapshot_digest },
                    ..
                },
                DeclarationSource::Published {
                    snapshot_digest: actual,
                    contract,
                },
            ) if snapshot_digest == actual => Some(contract.model()),
            _ => {
                return Err(EngineeringError::Integrity(
                    "comparison captured declaration mismatch",
                ))
            }
        };
        let declaration = sources
            .declaration
            .servers()
            .get(request.declaration.server)
            .ok_or_else(|| invalid("declared server selection is out of range"))?;
        let observation = sources
            .observation
            .servers()
            .get(request.observation.server)
            .ok_or_else(|| invalid("observed server selection is out of range"))?;
        checkpoint().map_err(Self::checkpoint_error)?;
        let domain_count = request.domains.len();
        let selection_bytes = domain_count
            .checked_mul(
                size_of::<&str>()
                    + size_of::<Option<ng_proto_iec61850::engineering::mapping::Rules>>(),
            )
            .ok_or_else(|| self.refuse(ComparisonRefusal::ScratchBytes))?;
        let mut remaining_bytes = self.remaining(
            self.settings.max_comparison_bytes,
            selection_bytes,
            ComparisonRefusal::ScratchBytes,
        )?;
        let mut remaining_work = self.remaining(
            self.settings.max_comparison_work,
            domain_count,
            ComparisonRefusal::Work,
        )?;
        let mut domains = Vec::new();
        domains
            .try_reserve_exact(domain_count)
            .map_err(|_| EngineeringError::Capacity("comparison selection allocation"))?;
        domains.extend(request.domains.iter().map(String::as_str));
        let mut applicability = None;
        if let Some(contract) = contract {
            let mut interruption = None;
            let value = Applicability::try_from(ApplicabilityInput {
                contract,
                maximum_bytes: remaining_bytes,
                maximum_work: remaining_work,
                checkpoint: &mut || {
                    checkpoint().map_err(|error| {
                        interruption = Some(error);
                        ng_gateway_sdk::error::DriverError::ServiceUnavailable
                    })
                },
            })
            .map_err(|error| match interruption {
                Some(error) => Self::checkpoint_error(error),
                None => match error {
                    ApplicabilityError::Work => self.refuse(ComparisonRefusal::Work),
                    ApplicabilityError::ScratchBytes => {
                        self.refuse(ComparisonRefusal::ScratchBytes)
                    }
                    error => EngineeringError::InvalidInput(
                        ng_gateway_sdk::error::DriverError::from(error).to_string(),
                    ),
                },
            })?;
            remaining_work =
                self.remaining(remaining_work, value.work_used(), ComparisonRefusal::Work)?;
            remaining_bytes = self.remaining(
                remaining_bytes,
                value.reserved_bytes(),
                ComparisonRefusal::ScratchBytes,
            )?;
            applicability = Some(value);
        }
        let mut mappings = Vec::new();
        mappings
            .try_reserve_exact(domains.len())
            .map_err(|_| EngineeringError::Capacity("comparison mapping allocation"))?;
        for domain in &domains {
            checkpoint().map_err(Self::checkpoint_error)?;
            if let Some(contract) = contract {
                remaining_work = self.remaining(
                    remaining_work,
                    contract.domains.len() * (domain.len() + 1) * 2,
                    ComparisonRefusal::Work,
                )?;
            }
            let mapping = match contract {
                Some(contract) if contract.domains.iter().any(|name| name == domain) => {
                    applicability
                        .as_ref()
                        .ok_or(EngineeringError::Integrity(
                            "comparison applicability owner",
                        ))?
                        .mapping(domain)
                        .map_err(|error| EngineeringError::InvalidInput(error.to_string()))?
                }
                _ => None,
            };
            mappings.push(mapping);
        }
        let result = Comparison::new(
            Input {
                declaration,
                observation,
                domains: &domains,
                mappings: &mappings,
            },
            Limits {
                max_items: self.settings.max_comparison_items,
                max_bytes: remaining_bytes,
                max_work: remaining_work,
                max_depth: 64,
            },
            checkpoint,
        )
        .map_err(|error| match error {
            Error::Invalid(reason) => invalid(reason),
            Error::Limit(Limit::Descriptors | Limit::Results) => {
                self.refuse(ComparisonRefusal::Descriptors)
            }
            Error::Limit(Limit::ScratchBytes) => self.refuse(ComparisonRefusal::ScratchBytes),
            Error::Limit(Limit::Work) => self.refuse(ComparisonRefusal::Work),
            Error::Limit(Limit::NativeAccessDepth | Limit::PathDepth) => {
                EngineeringError::Capacity("comparison native depth")
            }
            Error::Allocation => EngineeringError::Capacity("comparison allocation"),
            Error::Cancelled => EngineeringError::Stopping,
            Error::Deadline => EngineeringError::Deadline,
        })?;
        let mut summary = ComparisonSummary::default();
        for finding in result.findings() {
            match finding.status {
                Status::Agreement => summary.agreement += 1,
                Status::Conflict => summary.conflict += 1,
                Status::DeclaredOnly => summary.declared_only += 1,
                Status::ObservedOnly => summary.observed_only += 1,
                Status::Unknown => summary.unknown += 1,
            }
        }
        let accepted = |finding: &&ng_proto_iec61850::engineering::comparison::Finding<'_>| {
            request.statuses.is_empty()
                || request.statuses.iter().any(|status| {
                    matches!(
                        (status, finding.status),
                        (ComparisonStatus::Agreement, Status::Agreement)
                            | (ComparisonStatus::Conflict, Status::Conflict)
                            | (ComparisonStatus::DeclaredOnly, Status::DeclaredOnly)
                            | (ComparisonStatus::ObservedOnly, Status::ObservedOnly)
                            | (ComparisonStatus::Unknown, Status::Unknown)
                    )
                })
        };
        let total_facts = result.findings().len();
        let total = result.findings().iter().filter(accepted).count();
        let start = request.offset.min(total);
        let end = start.saturating_add(request.limit).min(total);
        let mut budget = PageBudget::new(self.settings.max_browse_bytes);
        budget.charge(2048)?;
        budget.charge_text(&sources.declaration_info.imported_by)?;
        budget.charge_text(&sources.observation_info.imported_by)?;
        for domain in &request.domains {
            budget.charge_text(domain)?;
        }
        budget.charge((end - start) * (size_of::<ComparisonFinding>() + 512))?;
        let mut findings = Vec::new();
        findings
            .try_reserve_exact(end - start)
            .map_err(|_| EngineeringError::Capacity("comparison page allocation"))?;
        for finding in result
            .findings()
            .iter()
            .filter(accepted)
            .skip(start)
            .take(end - start)
        {
            budget.charge(finding.location.path.len() * (size_of::<String>() + 32))?;
            findings.push(ComparisonFinding {
                location: ComparisonLocation {
                    domain: budget.text(finding.location.domain)?,
                    logical_node: finding
                        .location
                        .logical_node
                        .map(|name| budget.text(name))
                        .transpose()?,
                    functional_constraint: finding
                        .location
                        .functional_constraint
                        .map(|fc| budget.text(&fc.to_string()))
                        .transpose()?,
                    path: finding
                        .location
                        .path
                        .iter()
                        .map(|name| budget.text(name))
                        .collect::<Result<_, _>>()?,
                    member_index: finding.location.member_index,
                },
                status: match finding.status {
                    Status::Agreement => ComparisonStatus::Agreement,
                    Status::Conflict => ComparisonStatus::Conflict,
                    Status::DeclaredOnly => ComparisonStatus::DeclaredOnly,
                    Status::ObservedOnly => ComparisonStatus::ObservedOnly,
                    Status::Unknown => ComparisonStatus::Unknown,
                },
                reason: match finding.reason {
                    Reason::Representation => ComparisonReason::Representation,
                    Reason::ArrayDimensions => ComparisonReason::ArrayDimensions,
                    Reason::IedName => ComparisonReason::IedName,
                    Reason::DeviceEdition => ComparisonReason::DeviceEdition,
                    Reason::LogicalNodeClass => ComparisonReason::LogicalNodeClass,
                    Reason::InstanceValues => ComparisonReason::InstanceValues,
                    Reason::AccessRights => ComparisonReason::AccessRights,
                    Reason::DataObjectCdc => ComparisonReason::DataObjectCdc,
                    Reason::Transience => ComparisonReason::Transience,
                    Reason::EnumerationLabels => ComparisonReason::EnumerationLabels,
                    Reason::ValueKind => ComparisonReason::ValueKind,
                    Reason::ChangeTriggers => ComparisonReason::ChangeTriggers,
                    Reason::DefaultValues => ComparisonReason::DefaultValues,
                    Reason::ArrayPacking => ComparisonReason::ArrayPacking,
                    Reason::StructurePacking => ComparisonReason::StructurePacking,
                    Reason::Presence => ComparisonReason::Presence,
                    Reason::OrderedMembers => ComparisonReason::OrderedMembers,
                    Reason::Member => ComparisonReason::Member,
                    Reason::ReportKind => ComparisonReason::ReportKind,
                    Reason::ReportId => ComparisonReason::ReportId,
                    Reason::ReportDataSet => ComparisonReason::ReportDataSet,
                    Reason::ConfigurationRevision => ComparisonReason::ConfigurationRevision,
                    Reason::ReportOptions => ComparisonReason::ReportOptions,
                    Reason::ReportTriggers => ComparisonReason::ReportTriggers,
                    Reason::BufferTime => ComparisonReason::BufferTime,
                    Reason::IntegrityPeriod => ComparisonReason::IntegrityPeriod,
                    Reason::ReportAllocation => ComparisonReason::ReportAllocation,
                },
                declaration: finding
                    .declaration
                    .map(|value| {
                        budget.comparison_evidence(
                            value,
                            finding.reason,
                            false,
                            finding.location.functional_constraint,
                        )
                    })
                    .transpose()?,
                observation: finding
                    .observation
                    .map(|value| {
                        budget.comparison_evidence(
                            value,
                            finding.reason,
                            true,
                            finding.location.functional_constraint,
                        )
                    })
                    .transpose()?,
            });
        }
        Ok(ComparisonPage {
            declaration: sources.declaration_info,
            observation: sources.observation_info,
            declaration_server: request.declaration.server,
            observation_server: request.observation.server,
            domains: request.domains,
            summary,
            total,
            total_facts,
            offset: request.offset,
            findings,
        })
    }
}

impl PageBudget {
    fn comparison_evidence(
        &mut self,
        value: Evidence<'_>,
        reason: Reason,
        observed: bool,
        fc: Option<FunctionalConstraint>,
    ) -> Result<ComparisonEvidence, EngineeringError> {
        self.charge(size_of::<ComparisonEvidence>() + 512)?;
        Ok(match value {
            Evidence::Text(value) => ComparisonEvidence::Text {
                value: value.map(|text| self.text(text)).transpose()?,
            },
            Evidence::Count(count) => ComparisonEvidence::DeclarationValues { count },
            Evidence::DataSet(value) => ComparisonEvidence::DataSet {
                member_count: value.members.len(),
            },
            Evidence::Member(value) => ComparisonEvidence::Member {
                variable: self.native_variable(value)?,
            },
            Evidence::Report(value) => self.comparison_report(value)?,
            Evidence::Field(value) => self.comparison_field(value, reason, observed, fc)?,
        })
    }

    fn comparison_field(
        &mut self,
        value: &DataNode,
        reason: Reason,
        observed: bool,
        fc: Option<FunctionalConstraint>,
    ) -> Result<ComparisonEvidence, EngineeringError> {
        let projection = fc.and_then(|fc| {
            value
                .projections
                .iter()
                .find(|projection| projection.functional_constraint == fc)
        });
        Ok(match reason {
            Reason::AccessRights => ComparisonEvidence::Text { value: None },
            Reason::ArrayDimensions | Reason::ArrayPacking => ComparisonEvidence::Dimensions {
                axes: self.dimensions(
                    projection.map_or(value.array_dimensions.as_ref(), |projection| {
                        projection.array_dimensions.as_ref()
                    }),
                )?,
            },
            Reason::StructurePacking => ComparisonEvidence::Boolean {
                value: projection.map_or(value.structure_packed, |projection| {
                    projection.structure_packed
                }),
            },
            Reason::Transience => ComparisonEvidence::Boolean {
                value: match &value.kind {
                    NodeKind::DataObject { transient, .. } => *transient,
                    _ => None,
                },
            },
            Reason::DataObjectCdc => ComparisonEvidence::Text {
                value: match &value.kind {
                    NodeKind::DataObject { cdc, .. } => {
                        cdc.as_deref().map(|text| self.text(text)).transpose()?
                    }
                    _ => None,
                },
            },
            Reason::ValueKind => ComparisonEvidence::Text {
                value: value
                    .value_kind
                    .map(|kind| {
                        self.text(match kind {
                            ValueKind::Specification => "Spec",
                            ValueKind::Configuration => "Conf",
                            ValueKind::ReadOnly => "RO",
                            ValueKind::Set => "Set",
                        })
                    })
                    .transpose()?,
            },
            Reason::DefaultValues => ComparisonEvidence::DeclarationValues {
                count: if observed {
                    None
                } else {
                    Some(value.default_values.len())
                },
            },
            Reason::ChangeTriggers => match value.change_triggers {
                Some(triggers) => ComparisonEvidence::ChangeTriggers {
                    data_change: triggers.data_change,
                    quality_change: triggers.quality_change,
                    data_update: triggers.data_update,
                },
                None => ComparisonEvidence::Text { value: None },
            },
            Reason::EnumerationLabels => match &value.kind {
                NodeKind::Enumeration { type_id, values } => ComparisonEvidence::Enumeration {
                    type_id: self.text(type_id)?,
                    label_count: values.len(),
                },
                _ => ComparisonEvidence::Text { value: None },
            },
            _ => ComparisonEvidence::Representation {
                definition: self.definition(value)?,
            },
        })
    }

    fn comparison_report(
        &mut self,
        report: &ReportControl,
    ) -> Result<ComparisonEvidence, EngineeringError> {
        self.charge(2048)?;
        let data_set = report
            .data_set
            .as_ref()
            .map(|list| {
                Ok::<_, EngineeringError>(ReportDataSetView {
                    domain: self.text(&list.domain)?,
                    logical_node: self.text(&list.logical_node)?,
                    name: self.text(&list.name)?,
                })
            })
            .transpose()?;
        let (report_kind, label) = match report.kind {
            ng_proto_iec61850::mms::report::rcb::Kind::Buffered => {
                (ReportKind::Buffered, "buffered")
            }
            ng_proto_iec61850::mms::report::rcb::Kind::Unbuffered => {
                (ReportKind::Unbuffered, "unbuffered")
            }
        };
        self.charge_text(label)?;
        Ok(ComparisonEvidence::Report {
            report_kind,
            report_id: report
                .report_id
                .as_deref()
                .map(|text| self.text(text))
                .transpose()?,
            data_set,
            conf_rev: report.conf_rev,
            buffer_time_ms: report.buffer_time_ms,
            integrity_period_ms: report.integrity_period_ms,
            options: ComparisonReportOptions {
                sequence_number: report.options.sequence_number,
                report_time_stamp: report.options.report_time_stamp,
                reason_for_inclusion: report.options.reason_for_inclusion,
                data_set_name: report.options.data_set_name,
                data_reference: report.options.data_reference,
                entry_id: report.options.entry_id,
                conf_rev: report.options.conf_rev,
                buffer_overflow: report.options.buffer_overflow,
            },
            triggers: ComparisonReportTriggers {
                data_change: report.triggers.data_change,
                quality_change: report.triggers.quality_change,
                data_update: report.triggers.data_update,
                integrity: report.triggers.integrity,
                general_interrogation: report.triggers.general_interrogation,
            },
            evidence: self.report_evidence(&report.evidence)?,
        })
    }
}

fn invalid(reason: &'static str) -> EngineeringError {
    EngineeringError::InvalidInput(reason.into())
}

#[cfg(test)]
mod tests {
    use super::{Comparer, EngineeringQuotaMeter, Sources};
    use chrono::Utc;
    use ng_gateway_domain::{
        domain::engineering::{
            AssetInfo, AssetSelection, AssetSource, ComparisonReason, ComparisonRequest,
            ComparisonStatus, XmlEncoding,
        },
        error::engineering::EngineeringError,
        settings::EngineeringSettings,
    };
    use ng_gateway_sdk::engineering::{
        declarations::{
            DocumentReference, DocumentRole, Edition, IedContract, PartDeclaration, StandardPart,
        },
        AssetDigest, CapturedDeclarationProvenance, Compiled, DeclarationSource,
    };
    use ng_proto_iec61850::{
        engineering::{
            observation::{Fcd, Input, Limits as ObservationLimits},
            FunctionalConstraint, Model,
        },
        mms::codec::{TypeComponent, TypeSpecification},
        scl::{Document, Limits},
    };
    use std::{error::Error, sync::Arc, time::Instant};
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    struct Fixture {
        declaration: Model,
        observation: Model,
        declaration_info: AssetInfo,
        observation_info: AssetInfo,
        declarations: ng_gateway_sdk::engineering::DeclarationSource,
        quota: EngineeringQuotaMeter,
    }
    impl Fixture {
        fn new() -> Result<Self, Box<dyn Error>> {
            let declaration = Document::parse(
                include_bytes!(
                    "../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
                ),
                Limits::default(),
            )?
            .compile()?;
            let root = TypeSpecification::Structure {
                packed: false,
                components: vec![TypeComponent {
                    name: Some("stVal".into()),
                    specification: TypeSpecification::Integer(32),
                }],
            };
            let packed = TypeSpecification::Structure {
                packed: true,
                components: vec![TypeComponent {
                    name: Some("stVal".into()),
                    specification: TypeSpecification::Integer(32),
                }],
            };
            let fcds = [
                Fcd {
                    read: None,
                    domain: "PlantDomain",
                    logical_node: "GGIO1",
                    object: "Ind",
                    functional_constraint: FunctionalConstraint::St,
                    specification: &root,
                },
                Fcd {
                    read: None,
                    domain: "PlantDomain",
                    logical_node: "GGIO1",
                    object: "Ind",
                    functional_constraint: FunctionalConstraint::Mx,
                    specification: &packed,
                },
            ];
            let observation = Model::from_observations(
                Input {
                    variable_directories: &[],
                    named_types: &[],
                    domains: &["PlantDomain"],
                    fcds: &fcds,
                    data_sets: &[],
                    reports: &[],
                },
                ObservationLimits::default(),
            )?;
            let created_at = Utc::now();
            let declaration_info = AssetInfo {
                digest: AssetDigest::from([1; 32]),
                size_bytes: 1,
                source: AssetSource::Scl {
                    profile: "2007B4".into(),
                    encoding: XmlEncoding::Utf8,
                },
                imported_by: "test:operator".into(),
                created_at,
            };
            let observation_info = AssetInfo {
                digest: AssetDigest::from([2; 32]),
                size_bytes: 1,
                source: AssetSource::Mms {
                    declarations:
                        ng_gateway_sdk::engineering::CapturedDeclarationProvenance::Unrecorded {},
                    channel_id: 1,
                    configuration_revision: "1".parse()?,
                    capture_id: Uuid::from_u128(1),
                    configuration_epoch: "1".into(),
                    association_epoch: "1".into(),
                    started_at: created_at,
                    completed_at: created_at,
                },
                imported_by: "test:capture".into(),
                created_at,
            };
            Ok(Self {
                declaration,
                observation,
                declaration_info,
                observation_info,
                declarations: ng_gateway_sdk::engineering::DeclarationSource::Unrecorded,
                quota: EngineeringQuotaMeter::new(),
            })
        }
        fn request(&self) -> ComparisonRequest {
            ComparisonRequest {
                declaration: AssetSelection {
                    digest: self.declaration_info.digest,
                    server: 0,
                },
                observation: AssetSelection {
                    digest: self.observation_info.digest,
                    server: 0,
                },
                domains: vec!["PlantDomain".into()],
                statuses: Vec::new(),
                offset: 0,
                limit: 2,
            }
        }
        fn sources(&self) -> Sources<'_> {
            Sources {
                declaration: &self.declaration,
                observation: &self.observation,
                declaration_info: self.declaration_info.clone(),
                observation_info: self.observation_info.clone(),
                declarations: &self.declarations,
            }
        }
    }

    /// Only the original capture's matching snapshot, exact domain and inspected edition apply.
    #[test]
    fn object_reference_mapping_uses_admitted_capture_snapshot_without_domain_or_edition_fallback(
    ) -> Result<(), Box<dyn Error>> {
        for (width, expected_wire) in [
            (-129, ComparisonStatus::Agreement),
            (129, ComparisonStatus::Conflict),
        ] {
            for (domain, edition, expected) in [
                (
                    "PlantDomain",
                    Some(Edition {
                        major: 2,
                        amendment: 0,
                    }),
                    expected_wire,
                ),
                (
                    "OtherDomain",
                    Some(Edition {
                        major: 2,
                        amendment: 0,
                    }),
                    ComparisonStatus::Unknown,
                ),
                (
                    "PlantDomain",
                    Some(Edition {
                        major: 1,
                        amendment: 0,
                    }),
                    ComparisonStatus::Unknown,
                ),
                (
                    "PlantDomain",
                    Some(Edition {
                        major: 2,
                        amendment: 1,
                    }),
                    ComparisonStatus::Unknown,
                ),
                ("PlantDomain", None, ComparisonStatus::Unknown),
            ] {
                let mut fixture = Fixture::new()?;
                let source = include_str!(
                    "../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
                )
                .replace("bType=\"BOOLEAN\"", "bType=\"ObjRef\"")
                .replace("<Val>true</Val>", "<Val>PlantDomain/LLN0</Val>")
                .replace("<Val>false</Val>", "<Val>PlantDomain/LLN0</Val>");
                fixture.declaration =
                    Document::parse(source.as_bytes(), Limits::default())?.compile()?;
                let specification = TypeSpecification::Structure {
                    packed: false,
                    components: vec![TypeComponent {
                        name: Some("stVal".into()),
                        specification: TypeSpecification::VisibleString(width),
                    }],
                };
                fixture.observation = Model::from_observations(
                    Input {
                        variable_directories: &[],
                        named_types: &[],
                        domains: &["PlantDomain"],
                        fcds: &[Fcd {
                            read: None,
                            domain: "PlantDomain",
                            logical_node: "GGIO1",
                            object: "Ind",
                            functional_constraint: FunctionalConstraint::St,
                            specification: &specification,
                        }],
                        data_sets: &[],
                        reports: &[],
                    },
                    ObservationLimits::default(),
                )?;
                let documentary = AssetDigest::from([3; 32]);
                let snapshot = AssetDigest::from([4; 32]);
                let contract = IedContract {
                    manufacturer: None,
                    model: None,
                    firmware: None,
                    domains: vec![domain.into()],
                    documents: vec![DocumentReference {
                        digest: documentary,
                        roles: vec![DocumentRole::Pics],
                        label: "Immutable captured mapping declaration".into(),
                        locator: Some("Mapping81/ObjRef".into()),
                    }],
                    parts: edition
                        .map(|edition| PartDeclaration {
                            part: StandardPart::Mapping81,
                            edition,
                            publication: "Explicit inspected mapping".into(),
                            sources: vec![documentary],
                        })
                        .into_iter()
                        .collect(),
                    substitution: vec![],
                };
                let retained = contract.retained_bytes()?;
                fixture.declarations = DeclarationSource::Published {
                    snapshot_digest: snapshot,
                    contract: Arc::new(Compiled::new(contract, retained, Box::new(()))),
                };
                let AssetSource::Mms { declarations, .. } = &mut fixture.observation_info.source
                else {
                    return Err("MMS fixture provenance".into());
                };
                *declarations = CapturedDeclarationProvenance::Published {
                    snapshot_digest: snapshot,
                };
                let settings = EngineeringSettings::default();
                let mut request = fixture.request();
                request.limit = 64;
                let page = Comparer::new(&settings, &fixture.quota).page(
                    fixture.sources(),
                    request.clone(),
                    &mut || Ok(()),
                )?;
                let fact = page
                    .findings
                    .iter()
                    .find(|fact| {
                        fact.reason == ComparisonReason::Representation
                            && fact.location.path == ["Ind", "stVal"]
                    })
                    .ok_or("captured mapping fact")?;
                assert_eq!(fact.status, expected);
                let limited_bytes = EngineeringSettings {
                    max_comparison_bytes: 4096,
                    ..settings.clone()
                };
                let refusals = fixture.quota.snapshot();
                assert!(matches!(
                    Comparer::new(&limited_bytes, &fixture.quota).page(
                        fixture.sources(),
                        request.clone(),
                        &mut || Ok(())
                    ),
                    Err(EngineeringError::Capacity(_))
                ));
                let metered = fixture.quota.snapshot();
                assert_eq!(
                    metered.refused_comparison_scratch,
                    refusals.refused_comparison_scratch + 1
                );
                assert_eq!(
                    metered.refused_comparison_work,
                    refusals.refused_comparison_work
                );
                assert!(matches!(
                    Comparer::new(&settings, &fixture.quota).page(
                        fixture.sources(),
                        request.clone(),
                        &mut || Err(ng_proto_iec61850::engineering::comparison::Error::Cancelled)
                    ),
                    Err(EngineeringError::Stopping)
                ));
                let limited = EngineeringSettings {
                    max_comparison_work: 1,
                    ..settings.clone()
                };
                assert!(matches!(
                    Comparer::new(&limited, &fixture.quota).page(
                        fixture.sources(),
                        request.clone(),
                        &mut || Ok(())
                    ),
                    Err(EngineeringError::Capacity(_))
                ));
                let DeclarationSource::Published {
                    snapshot_digest, ..
                } = &mut fixture.declarations
                else {
                    return Err("published fixture source".into());
                };
                *snapshot_digest = AssetDigest::from([5; 32]);
                assert!(matches!(
                    Comparer::new(&settings, &fixture.quota).page(
                        fixture.sources(),
                        request,
                        &mut || Ok(())
                    ),
                    Err(EngineeringError::Integrity(
                        "comparison captured declaration mismatch"
                    ))
                ));
            }
        }
        Ok(())
    }

    /// Complete summaries, filtered pagination and exact source provenance remain independent.
    #[test]
    fn filtered_pages_preserve_all_fact_counts_and_both_original_roles(
    ) -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let settings = EngineeringSettings::default();
        let comparer = Comparer::new(&settings, &fixture.quota);
        let all = comparer.page(fixture.sources(), fixture.request(), &mut || Ok(()))?;
        assert_eq!(all.findings.len(), 2);
        assert!(all.total_facts > all.findings.len());
        assert_eq!(all.total, all.total_facts);
        assert_eq!(all.summary.conflict, 1);
        assert_eq!(all.observation.digest, fixture.observation_info.digest);
        let mut request = fixture.request();
        request.statuses = vec![ComparisonStatus::Conflict];
        request.limit = 1;
        let filtered = comparer.page(fixture.sources(), request.clone(), &mut || Ok(()))?;
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.total_facts, all.total_facts);
        assert_eq!(filtered.summary.unknown, all.summary.unknown);
        assert_eq!(filtered.findings[0].location.path, ["Ind", "stVal"]);
        assert_eq!(
            filtered.findings[0].reason,
            ComparisonReason::Representation
        );
        request.offset = 1;
        let empty = comparer.page(fixture.sources(), request, &mut || Ok(()))?;
        assert_eq!(empty.total, 1);
        assert!(empty.findings.is_empty());
        Ok(())
    }

    /// Resource exhaustion rejects the complete diagnostic instead of returning partial agreement.
    #[test]
    fn work_scratch_output_and_role_admission_fail_closed() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        for settings in [
            EngineeringSettings {
                max_comparison_work: 1,
                ..EngineeringSettings::default()
            },
            EngineeringSettings {
                max_comparison_bytes: 1,
                ..EngineeringSettings::default()
            },
            EngineeringSettings {
                max_comparison_items: 1,
                ..EngineeringSettings::default()
            },
            EngineeringSettings {
                max_browse_bytes: 4096,
                ..EngineeringSettings::default()
            },
        ] {
            assert!(matches!(
                Comparer::new(&settings, &fixture.quota).page(
                    fixture.sources(),
                    fixture.request(),
                    &mut || Ok(())
                ),
                Err(EngineeringError::Capacity(_))
            ));
        }
        let mut request = fixture.request();
        request.observation = request.declaration.clone();
        assert!(matches!(
            Comparer::validate(&request, 64),
            Err(EngineeringError::InvalidInput(_))
        ));
        let mut sources = fixture.sources();
        sources.observation_info.source = sources.declaration_info.source.clone();
        assert!(matches!(
            Comparer::new(&EngineeringSettings::default(), &fixture.quota).page(
                sources,
                fixture.request(),
                &mut || Ok(())
            ),
            Err(EngineeringError::InvalidInput(_))
        ));
        let sample = fixture.quota.snapshot();
        assert_eq!(sample.refused_comparison_descriptors, 1);
        assert_eq!(sample.refused_comparison_scratch, 1);
        assert_eq!(sample.refused_comparison_work, 1);
        let page = Comparer::new(&EngineeringSettings::default(), &fixture.quota).page(
            fixture.sources(),
            fixture.request(),
            &mut || Ok(()),
        )?;
        assert_eq!(page.findings.len(), 2);
        Ok(())
    }

    /// FC-specific packing stays observable when a union has no common packed value.
    #[test]
    fn exact_fc_projection_survives_union_packing_and_host_cancellation(
    ) -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let settings = EngineeringSettings::default();
        let comparer = Comparer::new(&settings, &fixture.quota);
        let mut request = fixture.request();
        request.limit = 64;
        request.statuses = vec![ComparisonStatus::Unknown];
        let page = comparer.page(fixture.sources(), request, &mut || Ok(()))?;
        let finding = page
            .findings
            .iter()
            .find(|finding| {
                finding.reason == ComparisonReason::StructurePacking
                    && finding.location.path == ["Ind"]
                    && finding.location.functional_constraint.as_deref() == Some("ST")
            })
            .ok_or("FC-specific packing diagnostic absent")?;
        assert!(matches!(
            finding.observation,
            Some(
                ng_gateway_domain::domain::engineering::ComparisonEvidence::Boolean {
                    value: Some(false)
                }
            )
        ));
        for (error, deadline) in [
            (
                ng_proto_iec61850::engineering::comparison::Error::Deadline,
                true,
            ),
            (
                ng_proto_iec61850::engineering::comparison::Error::Cancelled,
                false,
            ),
        ] {
            let mut error = Some(error);
            let result = comparer.page(fixture.sources(), fixture.request(), &mut || {
                error.take().map_or(Ok(()), Err)
            });
            assert!(matches!(result, Err(EngineeringError::Deadline)) == deadline);
            assert!(matches!(result, Err(EngineeringError::Stopping)) != deadline);
        }
        Ok(())
    }

    /// Reproducible local CPU curve; neither an IED nor target-hardware acceptance claim.
    #[test]
    #[ignore = "explicit release performance evidence"]
    fn comparison_capacity_curve() -> Result<(), Box<dyn Error>> {
        for count in [100, 1000, 4000, 16000] {
            let mut fixture = Fixture::new()?;
            let mut extras = String::new();
            for ordinal in 0..count {
                extras.push_str(&format!(
                    "<DA name=\"bench{ordinal}\" fc=\"ST\" bType=\"BOOLEAN\"/>"
                ));
            }
            let source = include_str!(
                "../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
            )
            .replace("<DA name=\"q\"", &(extras + "<DA name=\"q\""));
            fixture.declaration =
                Document::parse(source.as_bytes(), Limits::default())?.compile()?;
            let mut components = vec![
                TypeComponent {
                    name: Some("stVal".into()),
                    specification: TypeSpecification::Boolean,
                },
                TypeComponent {
                    name: Some("q".into()),
                    specification: TypeSpecification::BitString(-13),
                },
                TypeComponent {
                    name: Some("t".into()),
                    specification: TypeSpecification::UtcTime,
                },
            ];
            for ordinal in 0..count {
                components.push(TypeComponent {
                    name: Some(format!("bench{ordinal}").into()),
                    specification: TypeSpecification::Boolean,
                });
            }
            let root = TypeSpecification::Structure {
                packed: false,
                components,
            };
            let fcds = [Fcd {
                read: None,
                domain: "PlantDomain",
                logical_node: "GGIO1",
                object: "Ind",
                functional_constraint: FunctionalConstraint::St,
                specification: &root,
            }];
            fixture.observation = Model::from_observations(
                Input {
                    variable_directories: &[],
                    named_types: &[],
                    domains: &["PlantDomain"],
                    fcds: &fcds,
                    data_sets: &[],
                    reports: &[],
                },
                ObservationLimits {
                    max_nodes: 1_000_000,
                    max_bytes: 64 * 1024 * 1024,
                    ..ObservationLimits::default()
                },
            )?;
            for (policy, settings) in [
                ("default", EngineeringSettings::default()),
                (
                    "low-descriptor",
                    EngineeringSettings {
                        max_comparison_items: 65536,
                        ..EngineeringSettings::default()
                    },
                ),
                (
                    "wide",
                    EngineeringSettings {
                        max_comparison_items: 1_000_000,
                        max_comparison_bytes: 64 * 1024 * 1024,
                        max_comparison_work: 64 * 1024 * 1024,
                        ..EngineeringSettings::default()
                    },
                ),
            ] {
                let token = CancellationToken::new();
                let mut request = fixture.request();
                request.statuses = vec![ComparisonStatus::Conflict];
                request.limit = 1;
                let mut samples = Vec::new();
                let mut facts = None;
                let mut denied = None;
                let mut checkpoints = 0;
                for _ in 0..5 {
                    let started = Instant::now();
                    let result = Comparer::new(&settings, &fixture.quota).page(
                        fixture.sources(),
                        request.clone(),
                        &mut || {
                            checkpoints += 1;
                            if token.is_cancelled() {
                                Err(ng_proto_iec61850::engineering::comparison::Error::Cancelled)
                            } else if started.elapsed().as_secs() >= 15 {
                                Err(ng_proto_iec61850::engineering::comparison::Error::Deadline)
                            } else {
                                Ok(())
                            }
                        },
                    );
                    samples.push(started.elapsed().as_micros());
                    match result {
                        Ok(page) => {
                            assert_eq!(page.summary.conflict, 0);
                            facts = Some(page.total_facts);
                        }
                        Err(EngineeringError::Capacity(reason)) if policy == "low-descriptor" => {
                            denied = Some(reason);
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                samples.sort_unstable();
                println!(
                    "{}",
                    serde_json::json!({"kind":"comparison_cpu_curve","fields":count,"policy":policy,
                    "samples":samples.len(),"min_us":samples[0],"median_us":samples[2],"max_us":samples[4],
                    "facts":facts,"capacity_rejection":denied,"checkpoints":checkpoints})
                );
            }
        }
        Ok(())
    }
}
