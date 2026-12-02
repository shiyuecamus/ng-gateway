//! Project a comparison using its admitted source metadata and finding backing.

use super::{
    asset_projection::asset_info,
    browse_projection::{
        data_declaration, data_set, dimension, report_evidence, report_mode, variable,
        AlternateAccess, Dimensions, SliceView,
    },
};
use ng_gateway_contracts::management::engineering::comparison::{
    ComparisonEvidenceView, ComparisonFindingView, ComparisonLocationView, ComparisonPageView,
    ComparisonReasonView, ComparisonReportOptionsView, ComparisonReportTriggersView,
    ComparisonStatusView, ComparisonSummaryView,
};
use ng_gateway_domain::domain::engineering::{
    ComparisonEvidence, ComparisonFinding, ComparisonPage, ComparisonReason, ComparisonStatus,
};
use serde::{Serialize, Serializer};

/// Keep the original comparison page and admission through serialization.
pub(super) struct ComparisonBody(pub ComparisonPage);

impl Serialize for ComparisonBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let page = &self.0;
        ComparisonPageView {
            declaration: asset_info(&page.declaration),
            observation: asset_info(&page.observation),
            declaration_server: page.declaration_server,
            observation_server: page.observation_server,
            domains: &page.domains,
            summary: ComparisonSummaryView {
                agreement: page.summary.agreement,
                conflict: page.summary.conflict,
                declared_only: page.summary.declared_only,
                observed_only: page.summary.observed_only,
                unknown: page.summary.unknown,
            },
            total: page.total,
            total_facts: page.total_facts,
            offset: page.offset,
            findings: SliceView(&page.findings, finding),
        }
        .serialize(serializer)
    }
}

type Evidence<'a> = ComparisonEvidenceView<'a, Dimensions<'a>, AlternateAccess<'a>>;

fn finding(value: &ComparisonFinding) -> ComparisonFindingView<'_, Evidence<'_>> {
    ComparisonFindingView {
        location: ComparisonLocationView {
            domain: &value.location.domain,
            logical_node: value.location.logical_node.as_deref(),
            functional_constraint: value.location.functional_constraint.as_deref(),
            path: &value.location.path,
            member_index: value.location.member_index,
        },
        status: match value.status {
            ComparisonStatus::Agreement => ComparisonStatusView::Agreement,
            ComparisonStatus::Conflict => ComparisonStatusView::Conflict,
            ComparisonStatus::DeclaredOnly => ComparisonStatusView::DeclaredOnly,
            ComparisonStatus::ObservedOnly => ComparisonStatusView::ObservedOnly,
            ComparisonStatus::Unknown => ComparisonStatusView::Unknown,
        },
        reason: reason(value.reason),
        declaration: value.declaration.as_ref().map(evidence),
        observation: value.observation.as_ref().map(evidence),
    }
}

fn reason(value: ComparisonReason) -> ComparisonReasonView {
    match value {
        ComparisonReason::Representation => ComparisonReasonView::Representation,
        ComparisonReason::ArrayDimensions => ComparisonReasonView::ArrayDimensions,
        ComparisonReason::IedName => ComparisonReasonView::IedName,
        ComparisonReason::DeviceEdition => ComparisonReasonView::DeviceEdition,
        ComparisonReason::LogicalNodeClass => ComparisonReasonView::LogicalNodeClass,
        ComparisonReason::InstanceValues => ComparisonReasonView::InstanceValues,
        ComparisonReason::AccessRights => ComparisonReasonView::AccessRights,
        ComparisonReason::DataObjectCdc => ComparisonReasonView::DataObjectCdc,
        ComparisonReason::Transience => ComparisonReasonView::Transience,
        ComparisonReason::EnumerationLabels => ComparisonReasonView::EnumerationLabels,
        ComparisonReason::ValueKind => ComparisonReasonView::ValueKind,
        ComparisonReason::ChangeTriggers => ComparisonReasonView::ChangeTriggers,
        ComparisonReason::DefaultValues => ComparisonReasonView::DefaultValues,
        ComparisonReason::ArrayPacking => ComparisonReasonView::ArrayPacking,
        ComparisonReason::StructurePacking => ComparisonReasonView::StructurePacking,
        ComparisonReason::Presence => ComparisonReasonView::Presence,
        ComparisonReason::OrderedMembers => ComparisonReasonView::OrderedMembers,
        ComparisonReason::Member => ComparisonReasonView::Member,
        ComparisonReason::ReportKind => ComparisonReasonView::ReportKind,
        ComparisonReason::ReportId => ComparisonReasonView::ReportId,
        ComparisonReason::ReportDataSet => ComparisonReasonView::ReportDataSet,
        ComparisonReason::ConfigurationRevision => ComparisonReasonView::ConfigurationRevision,
        ComparisonReason::ReportOptions => ComparisonReasonView::ReportOptions,
        ComparisonReason::ReportTriggers => ComparisonReasonView::ReportTriggers,
        ComparisonReason::BufferTime => ComparisonReasonView::BufferTime,
        ComparisonReason::IntegrityPeriod => ComparisonReasonView::IntegrityPeriod,
        ComparisonReason::ReportAllocation => ComparisonReasonView::ReportAllocation,
    }
}

fn evidence(value: &ComparisonEvidence) -> Evidence<'_> {
    match value {
        ComparisonEvidence::Text { value } => ComparisonEvidenceView::Text {
            value: value.as_deref(),
        },
        ComparisonEvidence::Boolean { value } => ComparisonEvidenceView::Boolean { value: *value },
        ComparisonEvidence::Representation { definition } => {
            ComparisonEvidenceView::Representation {
                definition: data_declaration(definition),
            }
        }
        ComparisonEvidence::Dimensions { axes } => ComparisonEvidenceView::Dimensions {
            axes: SliceView(axes, dimension),
        },
        ComparisonEvidence::DeclarationValues { count } => {
            ComparisonEvidenceView::DeclarationValues { count: *count }
        }
        ComparisonEvidence::Enumeration {
            type_id,
            label_count,
        } => ComparisonEvidenceView::Enumeration {
            type_id,
            label_count: *label_count,
        },
        ComparisonEvidence::ChangeTriggers {
            data_change,
            quality_change,
            data_update,
        } => ComparisonEvidenceView::ChangeTriggers {
            data_change: *data_change,
            quality_change: *quality_change,
            data_update: *data_update,
        },
        ComparisonEvidence::DataSet { member_count } => ComparisonEvidenceView::DataSet {
            member_count: *member_count,
        },
        ComparisonEvidence::Member { variable: member } => ComparisonEvidenceView::Member {
            variable: variable(member),
        },
        ComparisonEvidence::Report {
            report_kind,
            report_id,
            data_set: set,
            conf_rev,
            buffer_time_ms,
            integrity_period_ms,
            options,
            triggers,
            evidence,
        } => ComparisonEvidenceView::Report {
            report_kind: report_mode(*report_kind),
            report_id: report_id.as_deref(),
            data_set: set.as_ref().map(data_set),
            conf_rev: *conf_rev,
            buffer_time_ms: *buffer_time_ms,
            integrity_period_ms: *integrity_period_ms,
            options: ComparisonReportOptionsView {
                sequence_number: options.sequence_number,
                report_time_stamp: options.report_time_stamp,
                reason_for_inclusion: options.reason_for_inclusion,
                data_set_name: options.data_set_name,
                data_reference: options.data_reference,
                entry_id: options.entry_id,
                conf_rev: options.conf_rev,
                buffer_overflow: options.buffer_overflow,
            },
            triggers: ComparisonReportTriggersView {
                data_change: triggers.data_change,
                quality_change: triggers.quality_change,
                data_update: triggers.data_update,
                integrity: triggers.integrity,
                general_interrogation: triggers.general_interrogation,
            },
            evidence: report_evidence(evidence),
        },
    }
}
