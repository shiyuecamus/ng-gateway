//! Project saved operator inputs without treating the previously compiled graph as a new command.

use super::super::page_projection::draft_channel;
use crate::{
    middleware::RequestContext,
    response::{engineering::EngineeringResponse, error::WebError, WebResult},
    ManagementServices,
};
use actix_web::web::{Data, Path, Query};
use ng_gateway_contracts::management::{
    channel::Sha256Digest,
    connection::DecimalU64,
    engineering::{
        browse::location::BrowseComponent,
        publication::{
            mapping::{goose, mms},
            request::{PublicationAcquisition as Acquisition, WorksheetQuery, WorksheetSource},
            view::WorksheetView,
        },
    },
};
use ng_gateway_domain::{
    domain::{
        commissioning::{
            iec61850::{Worksheet, WorksheetOrigin},
            DraftVersion,
        },
        configuration::ConfigurationRevision,
        engineering::{self, MappingPurpose, ReportReservation},
        engineering_goose::SourceRequest,
        engineering_goose_publication as multicast,
        engineering_publication::PublicationAcquisition,
    },
    ports::commissioning::Operator,
};
use ng_gateway_sdk::engineering::declarations::IedContract;
use uuid::Uuid;

type Leaf = mms::FieldTarget<Vec<BrowseComponent<String, Vec<u32>>>>;
type ReadPoint = mms::PointMapping<i16, mms::MappingPurpose<Leaf>>;
type Mms = mms::MappingRequest<ReadPoint, mms::ReportMapping>;
type Goose =
    goose::MappingRequest<goose::Device, goose::Source<String, SourceRequest>, goose::Point<i16>>;
type View = WorksheetView<Acquisition<Mms, Goose, IedContract>>;

/// The same caller, installation, version and body quotas apply to both recovery origins.
pub(super) async fn read(
    path: Path<(Uuid, ConfigurationRevision)>,
    query: Query<WorksheetQuery>,
    context: RequestContext,
    state: Data<ManagementServices>,
) -> WebResult<EngineeringResponse<View>> {
    let (draft_id, revision) = path.into_inner();
    let origin = match query.origin {
        WorksheetSource::Draft => WorksheetOrigin::Draft,
        WorksheetSource::Installed => WorksheetOrigin::Installed,
    };
    let operator = Operator {
        principal: context.principal.ok_or(WebError::Unauthorized)?,
        received_at: context.received_at,
    };
    let page = state
        .commissioning
        .worksheet(
            operator,
            DraftVersion {
                draft_id,
                revision: revision.into(),
            },
            origin,
        )
        .await?;
    Ok(EngineeringResponse(page.map(view)))
}

fn leaf(item: engineering::FieldTarget) -> Leaf {
    Leaf {
        functional_constraint: item.functional_constraint,
        domain: item.domain,
        logical_node: item.logical_node,
        path: item
            .path
            .into_iter()
            .map(|part| BrowseComponent {
                name: part.name,
                indices: part.indices,
            })
            .collect(),
    }
}

fn point(item: engineering::PointMapping) -> ReadPoint {
    let purpose = match item.purpose {
        MappingPurpose::Read {
            value,
            quality,
            source_time,
        } => mms::MappingPurpose::Read {
            value: leaf(value),
            quality: quality.map(leaf),
            source_time: source_time.map(leaf),
        },
        MappingPurpose::ReadWrite {
            value,
            quality,
            source_time,
            write,
        } => mms::MappingPurpose::ReadWrite {
            value: leaf(value),
            quality: quality.map(leaf),
            source_time: source_time.map(leaf),
            write: leaf(write),
        },
        MappingPurpose::ParameterWrite { target } => mms::MappingPurpose::ParameterWrite {
            target: leaf(target),
        },
        MappingPurpose::Control { target, policy } => mms::MappingPurpose::Control {
            target: leaf(target),
            policy: mms::ControlPolicy {
                expected_control_model: policy.expected_control_model,
                origin_category: policy.origin_category,
                origin_identifier_hex: policy.origin_identifier_hex,
                synchronism_check: policy.synchronism_check,
                interlocking_check: policy.interlocking_check,
                test: policy.test,
                sbo_class: policy.sbo_class.map(|mode| match mode {
                    engineering::SelectionClass::OperateOnce => mms::SelectionClass::OperateOnce,
                    engineering::SelectionClass::OperateMany => mms::SelectionClass::OperateMany,
                }),
                selection_timeout_ms: policy.selection_timeout_ms.map(DecimalU64),
                termination_timeout_ms: policy.termination_timeout_ms.map(DecimalU64),
            },
        },
    };
    ReadPoint {
        name: item.name,
        key: item.key,
        r#type: item.r#type as i16,
        unit: item.unit,
        purpose,
    }
}

fn report(item: engineering::ReportMapping) -> mms::ReportMapping {
    mms::ReportMapping {
        domain: item.domain,
        logical_node: item.logical_node,
        report_name: item.report_name,
        report_id: item.report_id,
        reservation: match item.reservation {
            ReportReservation::UrUnreserved => mms::ReportReservation::UrUnreserved {},
            ReportReservation::BrTimed { seconds } => mms::ReportReservation::BrTimed { seconds },
            ReportReservation::BrImplicitNoReservationField => {
                mms::ReportReservation::BrImplicitNoReservationField {}
            }
        },
        points: item
            .points
            .into_iter()
            .map(|v| mms::ReportPointMapping {
                point_index: v.point_index,
                value_member: v.value_member,
                quality_member: v.quality_member,
                time_member: v.time_member,
            })
            .collect(),
    }
}

fn field(item: multicast::Field) -> goose::Field {
    goose::Field {
        member_index: item.member_index,
        path: item
            .path
            .into_iter()
            .map(|step| match step {
                multicast::Step::Component(name) => goose::Step::Component(name),
                multicast::Step::Index(index) => goose::Step::Index(index),
            })
            .collect(),
    }
}

fn source(item: multicast::Source) -> goose::Source<String, SourceRequest> {
    goose::Source {
        id: item.id,
        selection: item.selection,
        publisher: item.publisher,
        tag: match item.tag {
            multicast::Tag::Untagged => goose::Tag::Untagged {},
            multicast::Tag::Tagged {
                identifier,
                priority,
            } => goose::Tag::Tagged {
                identifier,
                priority,
            },
        },
        traffic_domain: match item.traffic_domain {
            multicast::TrafficDomain::Normal => goose::TrafficDomain::Normal,
            multicast::TrafficDomain::Simulated => goose::TrafficDomain::Simulated,
        },
        tal_multiplier: item.tal_multiplier,
        expiry_offset_ms: item.expiry_offset_ms,
        max_tal_ms: item.max_tal_ms,
        recovery_confirmations: item.recovery_confirmations,
    }
}

fn view(worksheet: Worksheet) -> View {
    let channel = draft_channel(worksheet.request.connection());
    let acquisition = match worksheet.request.acquisition {
        PublicationAcquisition::Mms { contract, mapping } => Acquisition::Mms {
            contract,
            mapping: Mms {
                server: mapping.server,
                access_point: mapping.access_point,
                points: mapping.points.into_iter().map(point).collect(),
                reports: mapping.reports.into_iter().map(report).collect(),
            },
        },
        PublicationAcquisition::Goose { mapping } => Acquisition::Goose {
            mapping: Goose {
                devices: mapping
                    .devices
                    .into_iter()
                    .map(|d| goose::Device {
                        domain: d.domain,
                        name: d.name,
                    })
                    .collect(),
                sources: mapping.sources.into_iter().map(source).collect(),
                points: mapping
                    .points
                    .into_iter()
                    .map(|p| goose::Point {
                        source_index: p.source_index,
                        name: p.name,
                        key: p.key,
                        r#type: p.r#type as i16,
                        unit: p.unit,
                        value: field(p.value),
                        quality: p.quality.map(field),
                        source_time: p.source_time.map(field),
                    })
                    .collect(),
            },
        },
    };
    WorksheetView {
        asset_digest: Sha256Digest(worksheet.asset.into()),
        channel,
        acquisition,
    }
}
