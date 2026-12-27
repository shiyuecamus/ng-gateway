//! A compiled IEC worksheet enters the same draft, preview, confirmation and verified activation
//! path as every other source. The browser never supplies compiled point/RCB identifiers.

use crate::configuration::{publication::PreparedPublication, ConfigurationCoordinator};
use chrono::Utc;
use ng_gateway_domain::{
    domain::{
        commissioning::{
            iec61850::MappingRef, invalid, task::StationAddress, Authority, Draft, DraftVersion,
            Edit, Source,
        },
        engineering::AssetSource,
    },
    error::{engineering::EngineeringError, NGError, NGResult},
    ports::engineering::Engineering,
};
use ng_gateway_models::commissioning::{Coverage, Protocol, SourceKind};
use ng_gateway_runtime::admission::ByteBudget;
use sha2::{Digest, Sha256};
use uuid::Uuid;

impl ConfigurationCoordinator {
    pub(crate) async fn stage_project(
        &self,
        access: Authority,
        mut draft: Draft,
        proposal: &PreparedPublication,
        budget: &ByteBudget,
    ) -> NGResult<DraftVersion> {
        let version = draft.version;
        proposal.request.check_target(&draft)?;
        let mapping = &proposal.mapping.page;
        let asset = self
            .engineering
            .as_ref()
            .ok_or(NGError::ServiceUnavailable)?
            .asset_info(mapping.digest)
            .await?;
        let connection = proposal.request.connection();
        let mut coverage = Coverage {
            complete: true,
            ..Coverage::default()
        };
        let kind = match asset.source {
            AssetSource::Scl { .. } => SourceKind::Scl,
            AssetSource::DraftMms {
                draft_id,
                draft_revision,
                endpoint,
                driver_sha256,
                association_epoch,
                ..
            } if draft_id == version.draft_id
                && draft_revision <= u64::try_from(version.revision)?
                && proposal.identity.checksum == driver_sha256.to_string()
                && StationAddress::read(Protocol::Iec61850, &connection.driver_config)
                    == StationAddress::Literal(endpoint) =>
            {
                coverage.generation = Some(association_epoch);
                coverage.endpoint = Some(endpoint);
                SourceKind::Mms
            }
            AssetSource::Mms {
                channel_id,
                association_epoch,
                configuration_revision,
                ..
            } if Some(channel_id) == draft.channel_id
                && Some(i64::from(configuration_revision)) == draft.base_revision =>
            {
                coverage.generation = Some(association_epoch);
                SourceKind::Mms
            }
            _ => {
                return Err(invalid(
                    "IEC original is not authoritative for this draft, driver and endpoint",
                ))
            }
        };
        if draft.channel_id.is_none() {
            if draft
                .target
                .channel
                .as_ref()
                .is_some_and(|existing| existing != &connection)
                && draft.selected > 0
            {
                return Err(NGError::ConfigurationConflict(
                    "review already selected rows before changing the connection".into(),
                ));
            }
            draft.target.channel = Some(connection);
        }
        draft.target.validate(draft.channel_id, draft.device_id)?;
        let id = Uuid::new_v4();
        let source = Source {
            retired: 0,
            id,
            kind,
            label: "iec61850_mapping".into(),
            digest: mapping.digest.into(),
            asset: Some(mapping.digest),
            coverage,
            entries: mapping.points.len(),
            created_ms: Utc::now().timestamp_millis(),
        };
        let reference = MappingRef {
            source_id: id,
            asset: mapping.digest,
            points: source.entries,
            binding: proposal.binding,
            intent: Sha256::digest(proposal.request_json.as_bytes()).into(),
        };
        let _staging = budget
            .reserve(proposal.request_json.len().saturating_add(2 * 1024 * 1024))
            .ok_or(EngineeringError::Capacity("IEC candidate page"))?;
        self.commissioning
            .edit(access, version, Edit::BeginSource(source))
            .await?;
        let attempt = async {
            let mut rows = Vec::new();
            let mut bytes = 0;
            let mut after = 0;
            for index in 0..mapping.points.len() {
                let candidate = mapping.candidate(index)?;
                let size = serde_json::to_vec(&candidate)?.len();
                if rows.len() == 256 || bytes + size > 512 * 1024 {
                    let count = u32::try_from(rows.len())?;
                    self.commissioning
                        .edit(
                            access,
                            version,
                            Edit::Append {
                                source_id: id,
                                after,
                                rows,
                            },
                        )
                        .await?;
                    rows = Vec::new();
                    after += count;
                    bytes = 0;
                }
                rows.push(candidate);
                bytes += size;
            }
            if !rows.is_empty() {
                self.commissioning
                    .edit(
                        access,
                        version,
                        Edit::Append {
                            source_id: id,
                            after,
                            rows,
                        },
                    )
                    .await?;
            }
            self.commissioning
                .edit(
                    access,
                    version,
                    Edit::Map {
                        reference,
                        request: proposal.request_json.clone(),
                        target: draft.target,
                    },
                )
                .await
        }
        .await;
        if attempt.is_err() {
            if let Err(error) = self
                .commissioning
                .edit(access, version, Edit::Abandon(id))
                .await
            {
                tracing::warn!(%error,source_id=%id,"IEC source cleanup deferred");
            }
        }
        attempt
    }
}
