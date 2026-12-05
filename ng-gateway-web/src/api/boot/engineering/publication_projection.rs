//! Keep native mappings, review data and committed publication state within their response owner.

use super::{super::page_projection::configuration_state, browse_projection::SliceView};
use goose::{
    CapturedDeclarationsView, MappedSourceView, Source as GooseSource, Tag as GooseTag,
    TrafficDomain as GooseTrafficDomain,
};
use mms::{
    MappedReportView, MappingPreviewView, ReportPointMapping as MmsReportPointMapping,
    ReportReservation as MmsReportReservation,
};
use ng_gateway_contracts::management::{
    channel::{ChannelConfigurationView, ChannelPublicationView, Sha256Digest},
    engineering::publication::{
        mapping::{
            goose, mms, AcquisitionView, MappedDeviceView, MappedPointView, PublicationMappingView,
        },
        view::{
            PublicationPreviewView, PublicationReceiptView, PublicationRecordView,
            RemovedEntityView,
        },
    },
};
use ng_gateway_domain::domain::{
    configuration::ConfigurationView,
    engineering::{
        MappedDevice, MappedPoint, MappedReport, MappingPreview, ReportPointMapping,
        ReportReservation,
    },
    engineering_goose::SourceRequest,
    engineering_goose_publication::{MappedSource, Tag, TrafficDomain},
    engineering_publication::{
        CompiledAcquisition, EngineeringPublicationRecord, IedContractRecord, PublicationMapping,
        PublicationPreview, PublicationReceipt, RemovedEngineeringEntity,
    },
};
use ng_gateway_sdk::engineering::{declarations::IedContract, AssetDigest};
use serde::{Serialize, Serializer};

/// Serialize the current desired revision's contract from its admitted native backing.
pub(super) struct PublicationRecordBody(pub IedContractRecord);

impl Serialize for PublicationRecordBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        PublicationRecordView {
            publication: publication(&self.0.publication),
            contract: &self.0.contract,
        }
        .serialize(serializer)
    }
}

/// Serialize the admitted review while retaining the original mapping and document backing.
pub(super) struct PublicationPreviewBody(pub PublicationPreview);

impl Serialize for PublicationPreviewBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let preview = &self.0;
        PublicationPreviewView {
            preview_digest: Sha256Digest(preview.preview_digest.into()),
            current_configuration: preview.current_configuration.as_ref().map(configuration),
            mapping: mapping(&preview.mapping),
            device_ids: &preview.device_ids,
            point_ids: &preview.point_ids,
            removed: SliceView(&preview.removed, removed_entity),
            contract: preview.contract.as_ref(),
        }
        .serialize(serializer)
    }
}

/// Preserve the actual applied outcome and provenance until the receipt is encoded.
pub(super) struct PublicationReceiptBody(pub PublicationReceipt);

impl Serialize for PublicationReceiptBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        PublicationReceiptView {
            publication: publication(&self.0.publication),
            configuration: configuration(&self.0.configuration),
            contract: self.0.contract.as_ref(),
        }
        .serialize(serializer)
    }
}

fn removed_entity(entity: &RemovedEngineeringEntity) -> RemovedEntityView<'_> {
    RemovedEntityView {
        kind: &entity.kind,
        id: entity.id,
        name: &entity.name,
    }
}

fn publication(record: &EngineeringPublicationRecord) -> ChannelPublicationView<&str> {
    ChannelPublicationView {
        channel_id: record.channel_id,
        desired_revision: &record.desired_revision,
        base_revision: record.base_revision.as_deref(),
        source_digest: Sha256Digest(record.source_digest.into()),
        preview_digest: Sha256Digest(record.preview_digest.into()),
        published_by: &record.published_by,
        created_at: record.created_at,
    }
}

fn configuration(record: &ConfigurationView) -> ChannelConfigurationView<&str> {
    ChannelConfigurationView {
        channel_id: record.channel_id,
        desired_revision: &record.desired_revision,
        applied_revision: record.applied_revision.as_deref(),
        state: configuration_state(record.state),
        last_error: record.last_error.as_deref(),
        updated_at: record.updated_at,
    }
}

/// Borrow the complete bounded standalone preview until its response is written.
pub(super) struct MappingBody(pub MappingPreview);

impl Serialize for MappingBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let page = &self.0;
        MappingPreviewView {
            digest: Sha256Digest(page.digest.into()),
            server: page.server,
            access_point: page.access_point.as_deref(),
            devices: SliceView(&page.devices, device),
            points: SliceView(&page.points, point),
            reports: SliceView(&page.reports, report),
        }
        .serialize(serializer)
    }
}

type Report<'a> = MappedReportView<'a, SliceView<'a, ReportPointMapping, MmsReportPointMapping>>;
type Source<'a> =
    MappedSourceView<GooseSource<&'a str, &'a SourceRequest>, &'a IedContract, &'a [AssetDigest]>;
type Mapping<'a> = PublicationMappingView<
    SliceView<'a, MappedDevice, MappedDeviceView<'a>>,
    SliceView<'a, MappedPoint, MappedPointView<'a>>,
    AcquisitionView<
        'a,
        SliceView<'a, MappedReport, Report<'a>>,
        SliceView<'a, MappedSource, Source<'a>>,
    >,
>;

fn mapping(mapping: &PublicationMapping) -> Mapping<'_> {
    PublicationMappingView {
        digest: Sha256Digest(mapping.digest.into()),
        devices: SliceView(&mapping.devices, device),
        points: SliceView(&mapping.points, point),
        acquisition: match &mapping.acquisition {
            CompiledAcquisition::Mms {
                server,
                access_point,
                reports,
            } => AcquisitionView::Mms {
                server: *server,
                access_point: access_point.as_deref(),
                reports: SliceView(reports, report),
            },
            CompiledAcquisition::Goose {
                sources,
                device_names,
            } => AcquisitionView::Goose {
                sources: SliceView(sources, source),
                device_names,
            },
        },
    }
}

fn device(value: &MappedDevice) -> MappedDeviceView<'_> {
    MappedDeviceView {
        declared_instance: value.declared_instance.as_deref(),
        domain: &value.domain,
    }
}

fn point(value: &MappedPoint) -> MappedPointView<'_> {
    MappedPointView {
        device_index: value.device_index,
        name: &value.name,
        key: &value.key,
        r#type: value.r#type as i16,
        unit: value.unit.as_deref(),
        data_type: value.data_type as i16,
        access_mode: value.access_mode as i16,
        driver_config: &value.driver_config,
    }
}

fn report(value: &MappedReport) -> Report<'_> {
    MappedReportView {
        rcb: &value.rcb,
        kind: &value.kind,
        report_id: &value.report_id,
        data_set: &value.data_set,
        conf_rev: value.conf_rev,
        reservation: match value.reservation {
            ReportReservation::UrUnreserved => MmsReportReservation::UrUnreserved {},
            ReportReservation::BrTimed { seconds } => MmsReportReservation::BrTimed { seconds },
            ReportReservation::BrImplicitNoReservationField => {
                MmsReportReservation::BrImplicitNoReservationField {}
            }
        },
        members: &value.members,
        points: SliceView(&value.points, report_point),
    }
}

fn report_point(value: &ReportPointMapping) -> MmsReportPointMapping {
    MmsReportPointMapping {
        point_index: value.point_index,
        value_member: value.value_member,
        quality_member: value.quality_member,
        time_member: value.time_member,
    }
}

fn source(value: &MappedSource) -> Source<'_> {
    let source = &value.source;
    MappedSourceView {
        source: GooseSource {
            id: &source.id,
            selection: &source.selection,
            publisher: source.publisher,
            tag: match source.tag {
                Tag::Untagged => GooseTag::Untagged {},
                Tag::Tagged {
                    identifier,
                    priority,
                } => GooseTag::Tagged {
                    identifier,
                    priority,
                },
            },
            traffic_domain: match source.traffic_domain {
                TrafficDomain::Normal => GooseTrafficDomain::Normal,
                TrafficDomain::Simulated => GooseTrafficDomain::Simulated,
            },
            tal_multiplier: source.tal_multiplier,
            expiry_offset_ms: source.expiry_offset_ms,
            max_tal_ms: source.max_tal_ms,
            recovery_confirmations: source.recovery_confirmations,
        },
        declarations: CapturedDeclarationsView {
            snapshot_digest: Sha256Digest(value.declarations.snapshot_digest.into()),
            contract: &value.declarations.contract,
        },
        dependencies: &value.dependencies,
    }
}
