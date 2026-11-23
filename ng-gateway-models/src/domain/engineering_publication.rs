//! Reviewed engineering publication intent and durable configuration provenance.
use crate::web::input::RequestInput;
use ng_gateway_sdk::engineering::AssetDigest;

use super::{
    configuration::{ConfigurationRevision, ConfigurationView},
    engineering::{
        EngineeringOutput, MappedDevice, MappedPoint, MappedReport, MappingPreview, MappingRequest,
    },
    engineering_goose_publication,
};
use crate::authentication::AuthenticatedPrincipal;
use crate::enums::common::{ReportType, Status};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_error::NGResult;
use ng_gateway_sdk::engineering::declarations::IedContract;
use ng_gateway_sdk::southward::model::ConnectionPolicy;
use serde::{Deserialize, Serialize};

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

/// Host publication authority; offline ingestion retains its separate connection-free port.
#[async_trait]
pub trait EngineeringPublication: Send + Sync + 'static {
    /// Ordinary topology edits make earlier declarations historical, not current.
    async fn current_contract(
        &self,
        channel_id: i32,
    ) -> NGResult<EngineeringOutput<Option<IedContractRecord>>>;
    async fn preview(
        &self,
        digest: AssetDigest,
        request: RequestInput<PublicationRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<PublicationPreview>>>;

    async fn publish(
        &self,
        digest: AssetDigest,
        request: RequestInput<PublishRequest>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<PublicationReceipt>>;
}
