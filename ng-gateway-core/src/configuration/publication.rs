//! Complete engineering publication through the sole desired/activation owner.

use super::{stopping, ConfigurationCoordinator};
use crate::southward::{
    native_material::PreparedChannelMaterial, topology::topology_validation_error,
};
use chrono::Utc;
use ng_gateway_domain::{
    domain::{
        commissioning::publication::ReviewDigest,
        configuration::ConfigurationView,
        driver::DriverArtifactIdentity,
        engineering_publication::{
            PublicationMapping, PublicationPreview, PublicationRequest, RemovedEngineeringEntity,
        },
        resource_quota::{
            engineering_publication::{
                EngineeringPublicationQuotaSnapshot, EngineeringPublicationUsage,
            },
            QuotaAmount,
        },
    },
    error::{NGError, NGResult},
    ports::{engineering::EngineeringOutput, engineering_publication::PublicationSnapshot},
    settings::EngineeringSettings,
};
use std::{
    collections::BTreeSet,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tokio::time;
use tokio_util::sync::CancellationToken;

/// Only host compilation can construct this admitted payload; HTTP never submits compiled JSON.
pub(crate) struct PreparedPublication {
    pub(crate) request: PublicationRequest,
    pub(crate) mapping: EngineeringOutput<PublicationMapping>,
    pub(crate) identity: DriverArtifactIdentity,
    pub(crate) preview_digest: ReviewDigest,
    configuration: Option<ConfigurationView>,
    device_ids: Vec<Option<i32>>,
    point_ids: Vec<Option<i32>>,
    removed: Vec<RemovedEngineeringEntity>,
    pub(crate) request_json: String,
    pub(crate) binding: [u8; 32],
    prepared: Option<PreparedChannelMaterial>,
}

impl PreparedPublication {
    pub(crate) fn preview(self) -> EngineeringOutput<PublicationPreview> {
        self.mapping.map(|mapping| PublicationPreview {
            mapping,
            preview_digest: self.preview_digest,
            current_configuration: self.configuration,
            device_ids: self.device_ids,
            point_ids: self.point_ids,
            removed: self.removed,
            contract: self.request.acquisition.contract().cloned(),
        })
    }
}

impl ConfigurationCoordinator {
    pub(crate) async fn publication_snapshot(
        &self,
        request: &PublicationRequest,
        settings: &EngineeringSettings,
    ) -> NGResult<Box<dyn PublicationSnapshot>> {
        self.publication_store
            .preview(request, settings, &|id| self.loaded_driver(id))
            .await
    }

    pub(crate) async fn check_publication_names(
        &self,
        proposal: &PreparedPublication,
    ) -> NGResult<()> {
        self.publication_store
            .check_device_names(&proposal.request, &proposal.mapping.page)
            .await
    }

    fn loaded_driver(&self, id: i32) -> NGResult<DriverArtifactIdentity> {
        if self.before_commit_stop.is_cancelled() {
            return Err(stopping());
        }
        let registration = self
            .runtime
            .southward_registry
            .get(&id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| invalid("IEC engineering driver is not loaded"))?;
        let identity = registration.identity().clone();
        identity
            .validate()
            .map_err(|error| invalid(&error.to_string()))?;
        if identity.driver_type != "iec61850" {
            return Err(invalid("engineering target driver is not IEC 61850"));
        }
        Ok(identity)
    }

    /// Runs only in an admitted, joined engineering blocking lane; factories perform no IO here.
    pub(crate) fn prepare_publication(
        &self,
        request: PublicationRequest,
        mapping: EngineeringOutput<PublicationMapping>,
        snapshot: Box<dyn PublicationSnapshot>,
        settings: EngineeringSettings,
    ) -> NGResult<PreparedPublication> {
        if let Some(contract) = request.acquisition.contract() {
            let declared = contract
                .domains
                .iter()
                .map(String::as_str)
                .collect::<BTreeSet<_>>();
            let mapped = mapping
                .page
                .devices
                .iter()
                .map(|device| device.domain.as_str())
                .collect::<BTreeSet<_>>();
            if declared != mapped {
                return Err(invalid(
                    "IED contract LD bindings must exactly equal the published association domains",
                ));
            }
        }
        let reviewed = snapshot.review(&request, &mapping.page, settings.max_mapping_bytes)?;
        // Positive disposable ordinals are local to this validation value. They are
        // never persisted, returned as DB identities, or used to initialize a driver.
        let device_ids = (1..=mapping.page.devices.len())
            .map(|index| i32::try_from(index).map_err(|_| invalid("device ordinal overflow")))
            .collect::<NGResult<Vec<_>>>()?;
        let point_ids = (1..=mapping.page.points.len())
            .map(|index| i32::try_from(index).map_err(|_| invalid("point ordinal overflow")))
            .collect::<NGResult<Vec<_>>>()?;
        let topology = mapping
            .page
            .runtime_topology(&request, 1, &device_ids, &point_ids)?;
        self.runtime
            .validate_staged_topology(topology)
            .map_err(topology_validation_error)?;
        let request_json = serde_json::to_string(&request)?;
        Ok(PreparedPublication {
            request,
            mapping,
            identity: reviewed.identity,
            preview_digest: reviewed.digest,
            configuration: reviewed.configuration,
            device_ids: reviewed.device_ids,
            point_ids: reviewed.point_ids,
            removed: reviewed.removed,
            request_json,
            binding: reviewed.binding,
            prepared: None,
        })
    }

    /// Prepare without holding an SQL transaction or acquiring a live ingress generation.
    pub(crate) async fn prepare_publication_materials(
        &self,
        proposal: &mut PreparedPublication,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> NGResult<()> {
        let devices = (1..=proposal.mapping.page.devices.len())
            .map(|index| i32::try_from(index).map_err(|_| invalid("device ordinal overflow")))
            .collect::<NGResult<Vec<_>>>()?;
        let points = (1..=proposal.mapping.page.points.len())
            .map(|index| i32::try_from(index).map_err(|_| invalid("point ordinal overflow")))
            .collect::<NGResult<Vec<_>>>()?;
        let channel = proposal
            .mapping
            .page
            .runtime_topology(&proposal.request, 1, &devices, &points)?
            .channel;
        match &proposal.prepared {
            Some(prepared) => {
                self.runtime
                    .verify_channel_materials(channel, prepared, deadline, cancel)
                    .await?
            }
            None => {
                proposal.prepared = self
                    .runtime
                    .prepare_channel_materials(channel, deadline, cancel)
                    .await?
            }
        }
        Ok(())
    }

    /// Describe the actual writer's immutable limits and separate denial reasons.
    pub(crate) fn publication_quota(&self) -> EngineeringPublicationQuotaSnapshot {
        EngineeringPublicationQuotaSnapshot {
            owner_id: self.admission.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting: !self.stopping.load(Ordering::Acquire),
            max_publications: self.publications.limits.max_publications.into(),
            max_publication_bytes: QuotaAmount(self.publications.limits.max_publication_bytes),
            storage: None,
            refused_publication_count: QuotaAmount(self.publications.count.load(Ordering::Relaxed)),
            refused_publication_bytes: QuotaAmount(self.publications.bytes.load(Ordering::Relaxed)),
        }
    }

    /// Sample the actual SQLite count/charge using a bounded, read-only lookup.
    pub(crate) async fn publication_usage(&self) -> Option<EngineeringPublicationUsage> {
        let (count, bytes) =
            time::timeout(Duration::from_millis(250), self.publication_store.usage())
                .await
                .ok()?
                .ok()?;
        Some(EngineeringPublicationUsage {
            sampled_at: Utc::now(),
            used_count: QuotaAmount(count),
            used_bytes: QuotaAmount(bytes),
        })
    }
}

fn invalid(message: &str) -> NGError {
    NGError::ConfigurationError(message.into())
}
