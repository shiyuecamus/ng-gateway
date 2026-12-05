//! Complete engineering publication through the sole desired/activation owner.

use super::{stopping, topology_validation_error, CommittedChange, ConfigurationCoordinator};
use crate::{
    configuration::{DesiredActivation, HeldTopology, UnconfirmedConfiguration},
    southward::{
        native_material::PreparedChannelMaterial, topology::ValidatedChannelConfiguration,
    },
};
use chrono::Utc;
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthorizationDecision, SessionProof},
    domain::{
        configuration::ConfigurationView,
        driver::DriverArtifactIdentity,
        engineering_publication::{
            EngineeringPublicationRecord, PublicationMapping, PublicationPreview,
            PublicationRequest, PublicationTarget, RemovedEngineeringEntity,
        },
        resource_quota::{
            engineering_publication::{
                EngineeringPublicationQuotaSnapshot, EngineeringPublicationUsage,
            },
            QuotaAmount,
        },
    },
    error::{auth::AuthError, NGError, NGResult},
    ports::{
        engineering::EngineeringOutput,
        engineering_publication::{
            PublicationCommitFence, PublicationRefusal, PublicationRuntime, PublicationSnapshot,
        },
        topology::ChannelTopologyInput,
    },
    settings::EngineeringSettings,
    web::input::RequestInput,
};
use ng_gateway_repository::engineering_publication::PublicationWrite;
use ng_gateway_sdk::engineering::AssetDigest;
use serde::Serialize;
use std::{
    collections::BTreeSet,
    sync::{atomic::Ordering, Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::{sync::OwnedRwLockWriteGuard, time};
use tokio_util::sync::CancellationToken;

/// Only host compilation can construct this admitted payload; HTTP never submits compiled JSON.
#[derive(Serialize)]
pub(crate) struct PreparedPublication {
    pub(crate) request: PublicationRequest,
    pub(crate) mapping: EngineeringOutput<PublicationMapping>,
    identity: DriverArtifactIdentity,
    preview_digest: AssetDigest,
    #[serde(skip)]
    configuration: Option<ConfigurationView>,
    #[serde(skip)]
    device_ids: Vec<Option<i32>>,
    #[serde(skip)]
    point_ids: Vec<Option<i32>>,
    #[serde(skip)]
    removed: Vec<RemovedEngineeringEntity>,
    settings: EngineeringSettings,
    request_json: String,
    pub(crate) published_by: String,
    #[serde(skip)]
    authorization: Option<(AuthenticatedPrincipal, i64)>,
    #[serde(skip)]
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

    /// Recompilation must agree with the complete reviewed proposal, before entering the writer.
    pub(crate) fn authorize(
        &mut self,
        expected: AssetDigest,
        principal: AuthenticatedPrincipal,
        decision: AuthorizationDecision,
    ) -> NGResult<()> {
        if self.preview_digest != expected {
            return Err(conflict(
                "engineering preview changed; review a new complete preview",
            ));
        }
        if !decision.allowed || decision.credential_generation != principal.credential_generation {
            return Err(AuthError::Forbidden.into());
        }
        self.published_by = format!("user:{}", principal.user_id);
        self.authorization = Some((principal, decision.policy_revision));
        self.configuration = None;
        self.device_ids = Vec::new();
        self.point_ids = Vec::new();
        self.removed = Vec::new();
        Ok(())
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
            settings,
            request_json,
            published_by: String::new(),
            authorization: None,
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
            max_publications: self.publication_limits.max_publications.into(),
            max_publication_bytes: QuotaAmount(self.publication_limits.max_publication_bytes),
            storage: None,
            refused_publication_count: QuotaAmount(
                self.publication_count_refusals.load(Ordering::Relaxed),
            ),
            refused_publication_bytes: QuotaAmount(
                self.publication_byte_refusals.load(Ordering::Relaxed),
            ),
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

    pub(super) async fn commit_publication(
        &self,
        mut proposal: PreparedPublication,
        context: Option<&RequestInput<()>>,
    ) -> NGResult<(CommittedChange, EngineeringPublicationRecord)> {
        super::check_input(context)?;
        let receiving = context.ok_or(NGError::DataAdmission)?.storage_credit();
        if proposal.published_by.is_empty() {
            return Err(invalid(
                "engineering publication has no authorized principal",
            ));
        }
        let original = match proposal.request.target {
            PublicationTarget::Create => BTreeSet::new(),
            PublicationTarget::Replace { channel_id, .. } => BTreeSet::from([channel_id]),
        };
        let mut permits = self.channel_permits(&original).await?;
        let commit = tokio::select! {
            biased;
            _ = self.before_commit_stop.cancelled() => return Err(stopping()),
            guard = self.commit.lock() => guard,
        };
        self.prepare_publication_materials(
            &mut proposal,
            self.material_deadline()?,
            self.before_commit_stop.child_token(),
        )
        .await?;
        super::check_input(context)?;
        let mut runtime = RuntimeWrite {
            coordinator: self,
            permits: &mut permits,
            context,
            material: proposal.prepared.take(),
            validated: None,
            desired: Vec::new(),
        };
        let (principal, policy_revision) = proposal
            .authorization
            .as_ref()
            .ok_or_else(|| invalid("engineering publication has no authorization witness"))?;
        let authorization = (SessionProof::try_from(principal)?, *policy_revision);
        let publication = self
            .publication_store
            .commit(
                PublicationWrite {
                    request: proposal.request,
                    mapping: proposal.mapping,
                    identity: proposal.identity,
                    preview_digest: proposal.preview_digest,
                    settings: proposal.settings,
                    request_json: proposal.request_json,
                    published_by: proposal.published_by,
                    authorization,
                    old_channels: original,
                    publication_limits: self.publication_limits,
                    control_capacity: self.control_capacity,
                    receiving: receiving.clone(),
                },
                &mut runtime,
            )
            .await;
        let RuntimeWrite {
            desired,
            validated,
            material,
            ..
        } = runtime;
        let publication = match publication {
            Ok(value) => value,
            Err(error) => {
                if let Some(receipt) = error.unconfirmed_write() {
                    self.quarantine(UnconfirmedConfiguration {
                        receipt,
                        _topology: HeldTopology::Publication {
                            _desired: desired,
                            _validated: validated,
                            _material: material,
                        },
                        _channel_guards: permits,
                        _input: Some(receiving.clone()),
                        permit: OnceLock::new(),
                    });
                }
                return Err(error);
            }
        };
        let affected = vec![publication.channel_id];
        let revoke_errors = self.revoke_all(&affected);
        drop(commit);
        Ok((
            CommittedChange {
                desired,
                deleted: Vec::new(),
                affected,
                revoke_errors,
                channel_guards: permits,
            },
            publication,
        ))
    }
}

struct RuntimeWrite<'a> {
    coordinator: &'a ConfigurationCoordinator,
    permits: &'a mut Vec<OwnedRwLockWriteGuard<()>>,
    context: Option<&'a RequestInput<()>>,
    material: Option<PreparedChannelMaterial>,
    validated: Option<ValidatedChannelConfiguration>,
    desired: Vec<DesiredActivation>,
}

impl PublicationRuntime for RuntimeWrite<'_> {
    fn commit_fence(&self) -> PublicationCommitFence {
        PublicationCommitFence {
            stopping: self.coordinator.before_commit_stop.clone(),
            origin: self.context.map(|input| input.origin().clone()),
        }
    }
    fn driver_identity(&mut self, id: i32) -> NGResult<DriverArtifactIdentity> {
        self.coordinator.loaded_driver(id)
    }

    fn claim_channel(&mut self, id: i32) -> NGResult<()> {
        self.permits.push(
            self.coordinator
                .gates
                .lock_for(id)
                .try_write_owned()
                .map_err(|_| conflict("new engineering channel already has an operation owner"))?,
        );
        Ok(())
    }

    fn validate(&mut self, topology: ChannelTopologyInput) -> NGResult<i32> {
        let mut validated = self
            .coordinator
            .runtime
            .validate_staged_topology(topology)
            .map_err(topology_validation_error)?;
        validated.attach_materials(self.material.take())?;
        let id = validated.channel_id();
        self.validated = Some(validated);
        self.desired = Vec::with_capacity(1);
        Ok(id)
    }

    fn discard_validation(&mut self) {
        drop(self.validated.take());
        self.desired = Vec::new();
    }

    fn refuse_publication(&self, refusal: PublicationRefusal) {
        let counter = match refusal {
            PublicationRefusal::Count => &self.coordinator.publication_count_refusals,
            PublicationRefusal::Bytes => &self.coordinator.publication_byte_refusals,
        };
        let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
            Some(previous.saturating_add(1))
        });
    }

    fn check_stopping(&self) -> NGResult<()> {
        if self.coordinator.before_commit_stop.is_cancelled() {
            return Err(stopping());
        }
        Ok(())
    }

    fn ready_to_commit(&mut self, revision: u64) -> NGResult<()> {
        super::check_input(self.context)?;
        let configuration = self
            .validated
            .take()
            .ok_or_else(|| invalid("publication has no validated desired topology"))?;
        self.desired.push(DesiredActivation {
            configuration,
            revision,
        });
        Ok(())
    }
}

fn invalid(message: &str) -> NGError {
    NGError::ConfigurationError(message.into())
}

fn conflict(message: &str) -> NGError {
    NGError::ConfigurationConflict(message.into())
}
