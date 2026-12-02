//! Reviewed engineering publication intent and durable configuration provenance.
use super::{
    configuration::{ConfigurationRevision, ConfigurationView},
    engineering::{MappedDevice, MappedPoint, MappedReport, MappingPreview, MappingRequest},
    engineering_goose_publication,
};
use crate::{
    enums::common::{CollectionType, ReportType, Status},
    error::{NGError, NGResult},
    ports::topology::{ChannelInput, ChannelTopologyInput},
};
use chrono::{DateTime, Utc};
use ng_gateway_sdk::{
    engineering::{declarations::IedContract, AssetDigest},
    southward::{
        model::{ChannelModel, ConnectionPolicy, DeviceModel, PointModel},
        types::Status as RuntimeStatus,
    },
    transform::Transform,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Replace requires the exact desired revision reviewed by this operator.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum PublicationTarget {
    /// Create a new complete channel; name conflicts are checked transactionally.
    Create,
    /// Replace one complete desired topology, preserving matching device/point identities.
    Replace {
        channel_id: i32,
        /// Canonical positive decimal in the signed SQLite integer domain.
        base_revision: ConfigurationRevision,
    },
}

/// Explicit host/connection policy; acquisition type and sources belong to the compiler.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublicationChannel {
    pub name: String,
    pub driver_id: i32,
    /// Reviewed activation intent, independent of declared SCL values.
    pub status: Status,
    /// Polling period; report mode requires absence.
    pub period: Option<u32>,
    pub report_type: ReportType,
    pub connection_policy: ConnectionPolicy,
    /// Exact native transport, association and optional limits; no acquisition/source overrides.
    pub connection_config: serde_json::Value,
}

/// The same complete intent is recompiled and checked at preview and commit.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublicationRequest {
    pub target: PublicationTarget,
    pub channel: PublicationChannel,
    /// Complete protocol-specific intent; raw transport fields cannot select a protocol.
    pub acquisition: PublicationAcquisition,
}

/// MMS association declarations and GOOSE per-source capture evidence have different owners.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "camelCase", deny_unknown_fields)]
pub enum PublicationAcquisition {
    /// One complete MMS association, including polling/reporting and reviewed documentary claims.
    Mms {
        mapping: MappingRequest,
        contract: Box<IedContract>,
    },
    /// One complete native source group, with independent exact captured documentary sources.
    Goose {
        mapping: engineering_goose_publication::MappingRequest,
    },
}

impl PublicationAcquisition {
    /// Only an MMS association owns one current IED contract; a GOOSE interface never invents one.
    pub fn contract(&self) -> Option<&IedContract> {
        match self {
            Self::Mms { contract, .. } => Some(contract),
            Self::Goose { .. } => None,
        }
    }
}

/// Complete common topology keeps protocol ownership explicit in the compiled acquisition.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicationMapping {
    /// Exact primary immutable declaration original.
    pub digest: AssetDigest,
    /// Compiled logical-device identities, before SQL ID allocation.
    pub devices: Vec<MappedDevice>,
    /// Complete native point payloads in reviewed order.
    pub points: Vec<MappedPoint>,
    /// Protocol-specific original owners and source policy.
    pub acquisition: CompiledAcquisition,
}

/// Every actual source and member remains distinct from runtime activation state.
#[derive(Debug, Serialize)]
#[serde(
    tag = "protocol",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum CompiledAcquisition {
    /// Exact declared or observed MMS server and complete RCB bindings.
    Mms {
        server: usize,
        access_point: Option<String>,
        reports: Vec<MappedReport>,
    },
    /// Full source-specific captured declarations and immutable dependencies.
    Goose {
        sources: Vec<engineering_goose_publication::MappedSource>,
        device_names: Vec<String>,
    },
}

impl From<MappingPreview> for PublicationMapping {
    fn from(mapping: MappingPreview) -> Self {
        let MappingPreview {
            digest,
            server,
            access_point,
            devices,
            points,
            reports,
        } = mapping;
        Self {
            digest,
            devices,
            points,
            acquisition: CompiledAcquisition::Mms {
                server,
                access_point,
                reports,
            },
        }
    }
}

impl From<engineering_goose_publication::Mapping> for PublicationMapping {
    fn from(mapping: engineering_goose_publication::Mapping) -> Self {
        let engineering_goose_publication::Mapping {
            digest,
            devices,
            points,
            sources,
            device_names,
        } = mapping;
        Self {
            digest,
            devices,
            points,
            acquisition: CompiledAcquisition::Goose {
                sources,
                device_names,
            },
        }
    }
}

/// A preview digest binds source, request, prior topology/revision and loaded artifact.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublishRequest {
    pub proposal: PublicationRequest,
    pub preview_digest: AssetDigest,
}

/// Explicit removals must be reviewed before replacing the whole desired topology.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovedEngineeringEntity {
    /// Device, point or action; IDs refer only to existing persisted entities.
    pub kind: String,
    pub id: i32,
    pub name: String,
}

/// Complete source binding plus deterministic conflict and identity preview.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicationPreview {
    pub preview_digest: AssetDigest,
    pub current_configuration: Option<ConfigurationView>,
    pub mapping: PublicationMapping,
    /// Persisted IDs retained in proposal order, absent for new entities.
    pub device_ids: Vec<Option<i32>>,
    pub point_ids: Vec<Option<i32>>,
    pub removed: Vec<RemovedEngineeringEntity>,
    /// Reviewed declarations are evidence, never runtime capability grants.
    pub contract: Option<IedContract>,
}

/// Immutable transaction evidence; applied state remains in ConfigurationView.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EngineeringPublicationRecord {
    pub channel_id: i32,
    pub desired_revision: String,
    pub base_revision: Option<String>,
    pub source_digest: AssetDigest,
    pub preview_digest: AssetDigest,
    pub published_by: String,
    pub created_at: DateTime<Utc>,
}

/// Commit acknowledgment includes the actual activation outcome, including Failed.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicationReceipt {
    pub publication: EngineeringPublicationRecord,
    pub configuration: ConfigurationView,
    /// The exact declarations committed with this desired revision.
    pub contract: Option<IedContract>,
}

/// Detail-only projection keeps association contracts out of unbounded channel lists.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IedContractRecord {
    /// Provenance must belong to the currently displayed desired revision.
    pub publication: EngineeringPublicationRecord,
    /// Complete operator declarations with original-byte references.
    pub contract: IedContract,
}

impl PublicationMapping {
    /// The validated business identity of an MMS domain or GOOSE device.
    pub fn device_name(&self, index: usize) -> NGResult<&str> {
        match &self.acquisition {
            CompiledAcquisition::Mms { .. } => {
                self.devices.get(index).map(|device| device.domain.as_str())
            }
            CompiledAcquisition::Goose { device_names, .. } => {
                device_names.get(index).map(String::as_str)
            }
        }
        .ok_or_else(|| invalid("complete publication device identity is absent"))
    }

    /// Materialize one reviewed runtime topology using only the supplied ordinal identities.
    pub fn runtime_topology(
        &self,
        request: &PublicationRequest,
        channel_id: i32,
        device_ids: &[i32],
        point_ids: &[i32],
    ) -> NGResult<ChannelTopologyInput> {
        let channel = self.channel_input(request, channel_id, point_ids)?;
        let mut devices = Vec::with_capacity(self.devices.len());
        for index in 0..self.devices.len() {
            let id = *device_ids
                .get(index)
                .ok_or_else(|| invalid("candidate device ordinal is absent"))?;
            devices.push((
                self.device_model(index, id, channel_id)?,
                Vec::new(),
                Vec::new(),
            ));
        }
        for (index, mapped) in self.points.iter().enumerate() {
            let id = *point_ids
                .get(index)
                .ok_or_else(|| invalid("candidate point ordinal is absent"))?;
            let (device, points, _) = devices
                .get_mut(mapped.device_index)
                .ok_or_else(|| invalid("candidate point device ordinal is absent"))?;
            points.push(PointModel {
                id,
                device_id: device.id,
                name: mapped.name.clone(),
                key: mapped.key.clone(),
                r#type: mapped.r#type.into(),
                data_type: mapped.data_type.into(),
                access_mode: mapped.access_mode.into(),
                unit: mapped.unit.clone(),
                min_value: None,
                max_value: None,
                transform: Transform::default(),
                driver_config: mapped.driver_config.clone(),
            });
        }
        Ok(ChannelTopologyInput { channel, devices })
    }

    /// Materialize one reviewed device for the supplied channel and device identities.
    pub fn device_model(&self, index: usize, id: i32, channel_id: i32) -> NGResult<DeviceModel> {
        let mapped = self
            .devices
            .get(index)
            .ok_or_else(|| invalid("complete publication device identity is absent"))?;
        Ok(DeviceModel {
            id,
            channel_id,
            device_name: self.device_name(index)?.to_owned(),
            device_type: "IEC61850".into(),
            status: RuntimeStatus::Enabled,
            driver_config: Some(json!({"logicalDevice": mapped.domain})),
        })
    }

    /// Bind the complete protocol configuration to the provided point identities.
    pub fn driver_config(
        &self,
        connection: &Value,
        point_ids: &[i32],
    ) -> NGResult<(CollectionType, Value)> {
        let mut config = connection
            .as_object()
            .ok_or_else(|| invalid("connection configuration is not an object"))?
            .clone();
        let collection_type = match &self.acquisition {
            CompiledAcquisition::Mms { reports, .. } => {
                let mut sources = Vec::with_capacity(reports.len());
                for report in reports {
                    let mut points = Vec::with_capacity(report.points.len());
                    for field in &report.points {
                        let point_id = *point_ids
                            .get(field.point_index)
                            .ok_or_else(|| invalid("report point ordinal is absent"))?;
                        points.push(json!({"pointId":point_id,"valueMember":field.value_member,"qualityMember":field.quality_member,"timeMember":field.time_member}));
                    }
                    sources.push(json!({"rcb":report.rcb,"kind":report.kind,"reportId":report.report_id,"dataSet":report.data_set,"confRev":report.conf_rev,"reservation":report.reservation,"members":report.members,"points":points}));
                }
                config.insert("reportSources".into(), Value::Array(sources));
                if reports.is_empty() {
                    CollectionType::Collection
                } else {
                    CollectionType::Report
                }
            }
            CompiledAcquisition::Goose { sources, .. } => {
                let sources=sources.iter().map(|mapped|{
                    let source=&mapped.source;let selected=&source.selection;
                    json!({"id":source.id,"reference":{"declaration":selected.declaration,"observation":selected.observation,"domain":selected.domain,
                        "control":selected.control,"accessPoint":selected.access_point,"subnetwork":selected.subnetwork},"namespaces":selected.namespaces,
                        "publisher":source.publisher,"tag":source.tag,"trafficDomain":source.traffic_domain,"talMultiplier":source.tal_multiplier,
                        "expiryOffsetMs":source.expiry_offset_ms,"maxTalMs":source.max_tal_ms,"recoveryConfirmations":source.recovery_confirmations})
                }).collect();
                config.insert("sources".into(), Value::Array(sources));
                CollectionType::Report
            }
        };
        Ok((collection_type, Value::Object(config)))
    }

    /// Keep policy validation in the channel result until the installed factory is selected.
    fn channel_input(
        &self,
        request: &PublicationRequest,
        id: i32,
        point_ids: &[i32],
    ) -> NGResult<ChannelInput> {
        let channel = &request.channel;
        let (collection_type, driver_config) =
            self.driver_config(&channel.connection_config, point_ids)?;
        let driver_id = channel.driver_id;
        let status = channel.status.into();
        let model = channel
            .connection_policy
            .validate()
            .map(|()| ChannelModel {
                id,
                driver_id,
                name: channel.name.clone(),
                collection_type: collection_type.into(),
                period: channel.period,
                report_type: channel.report_type.into(),
                status,
                connection_policy: channel.connection_policy.clone(),
                driver_config,
            })
            .map_err(|error| NGError::StdError(Box::new(error)));
        Ok(ChannelInput {
            channel_id: id,
            driver_id,
            status,
            model,
        })
    }
}

fn invalid(message: &str) -> NGError {
    NGError::ConfigurationError(message.into())
}
