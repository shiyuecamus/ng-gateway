//! Complete engineering publication through the sole desired/activation owner.

use super::{configuration_error, stopping, CommittedChange, ConfigurationCoordinator};
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{
    authentication::{AuthenticatedPrincipal, AuthorizationDecision},
    domain::{
        configuration::ConfigurationView,
        driver::DriverArtifactIdentity,
        engineering::{AssetSource, EngineeringOutput},
        engineering_publication::{
            CompiledAcquisition, EngineeringPublicationRecord, PublicationAcquisition,
            PublicationMapping, PublicationPreview, PublicationRequest, PublicationTarget,
            RemovedEngineeringEntity,
        },
        resource_quota::{
            engineering_publication::{
                EngineeringPublicationQuotaSnapshot, EngineeringPublicationUsage,
            },
            QuotaAmount,
        },
    },
    entities::{channel, device, point},
    enums::common::{CollectionType, Status},
    settings::EngineeringSettings,
};
use ng_gateway_repository::{
    action::ActionRepository,
    auth_identity::AuthIdentityRepository,
    channel_configuration::ChannelConfigurationRepository,
    configuration_change::ChannelTopology,
    control_authority::ControlAuthorityRepository,
    device::DeviceRepository,
    engineering_asset::EngineeringAssetRepository,
    engineering_publication::{EngineeringPublicationRepository, PublicationInsert},
    point::PointRepository,
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use ng_gateway_sdk::engineering::{declarations::DocumentRole, AssetDigest};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, IntoActiveModel, Set,
    TransactionTrait,
};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tokio::sync::OwnedRwLockWriteGuard;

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
    prepared: Option<ng_gateway_sdk::southward::preparation::Prepared>,
}

impl PreparedPublication {
    /// Check only the business names from the validated mapping.
    pub(crate) async fn check_device_names<C: ConnectionTrait>(&self, db: &C) -> NGResult<()> {
        let retained_channel = match self.request.target {
            PublicationTarget::Create => None,
            PublicationTarget::Replace { channel_id, .. } => Some(channel_id),
        };
        let mapping = &self.mapping.page;
        let names = (0..mapping.devices.len())
            .map(|index| publication_device_name(mapping, index))
            .collect::<NGResult<Vec<_>>>()?;
        EngineeringPublicationRepository::check_device_names(db, &names, retained_channel).await
    }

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
            return Err(ng_gateway_error::auth::AuthError::Forbidden.into());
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

/// Transaction snapshot is bounded before materialization and sorted before hashing.
pub(crate) struct PublicationSnapshot {
    topology: Option<ChannelTopology>,
    configuration: Option<ConfigurationView>,
    identity: DriverArtifactIdentity,
}

impl ConfigurationCoordinator {
    pub(crate) async fn publication_snapshot<C: ConnectionTrait>(
        &self,
        db: &C,
        request: &PublicationRequest,
        settings: &EngineeringSettings,
    ) -> NGResult<PublicationSnapshot> {
        validate_request(request)?;
        for document in request
            .acquisition
            .contract()
            .into_iter()
            .flat_map(|contract| &contract.documents)
        {
            let source = EngineeringAssetRepository::get(db, document.digest)
                .await?
                .ok_or_else(|| {
                    conflict("IED supporting document is absent from the durable catalog")
                })?;
            // Namespace originals retain their parsed provenance and cannot stand in for PICS.
            let admitted = match &source.source {
                AssetSource::Document {} => true,
                AssetSource::Nsd { .. } => {
                    document.roles.as_slice() == [DocumentRole::StandardReference]
                }
                _ => false,
            };
            if !admitted {
                return Err(invalid(
                    "IED references require supporting documents or explicit NSD standard-reference originals",
                ));
            }
        }
        if self.before_commit_stop.is_cancelled() {
            return Err(stopping());
        }
        let registration = self
            .runtime
            .southward_registry
            .get(&request.channel.driver_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| invalid("IEC engineering driver is not loaded"))?;
        let identity = registration.identity().clone();
        identity
            .validate()
            .map_err(|error| invalid(&error.to_string()))?;
        if identity.driver_type != "iec61850" {
            return Err(invalid("engineering target driver is not IEC 61850"));
        }
        let (topology, configuration) = match &request.target {
            PublicationTarget::Create => (None, None),
            PublicationTarget::Replace {
                channel_id,
                base_revision,
            } => {
                let expected = i64::from(*base_revision);
                let state = ChannelConfigurationRepository::get(db, *channel_id)
                    .await
                    .map_err(configuration_error)?
                    .ok_or_else(|| conflict("engineering target configuration is absent"))?;
                if state.desired_revision != expected {
                    return Err(conflict("engineering base revision changed"));
                }
                let topology = EngineeringPublicationRepository::snapshot(
                    db,
                    *channel_id,
                    settings
                        .max_mapping_points
                        .saturating_mul(3)
                        .saturating_add(1),
                    settings.max_mapping_bytes,
                )
                .await?;
                if topology.channel.driver_id != request.channel.driver_id {
                    return Err(invalid(
                        "IEC engineering replacement cannot change the channel driver identity",
                    ));
                }
                (Some(topology), Some(ConfigurationView::try_from(&state)?))
            }
        };
        EngineeringPublicationRepository::check_name(
            db,
            &request.channel.name,
            topology.as_ref().map(|prior| prior.channel.id),
        )
        .await?;
        // Persisted metadata must still name the factory's actual loaded bytes.
        let driver =
            ng_gateway_models::entities::driver::Entity::find_by_id(request.channel.driver_id)
                .one(db)
                .await?
                .ok_or_else(|| invalid("engineering driver definition is absent"))?;
        if DriverArtifactIdentity::try_from(&driver).map_err(|error| invalid(&error.to_string()))?
            != identity
        {
            return Err(conflict(
                "engineering driver definition differs from its loaded artifact",
            ));
        }
        Ok(PublicationSnapshot {
            topology,
            configuration,
            identity,
        })
    }

    /// Runs only in an admitted, joined engineering blocking lane; factories perform no IO here.
    pub(crate) fn prepare_publication(
        &self,
        request: PublicationRequest,
        mapping: EngineeringOutput<PublicationMapping>,
        snapshot: PublicationSnapshot,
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
        let identities = identities(snapshot.topology.as_ref(), &mapping.page)?;
        let preview_digest = preview_digest(
            &request,
            &mapping.page,
            snapshot.topology.as_ref(),
            &snapshot.identity,
            settings.max_mapping_bytes,
        )?;
        // Positive disposable ordinals are local to this validation value. They are
        // never persisted, returned as DB identities, or used to initialize a driver.
        let device_ids = (1..=mapping.page.devices.len())
            .map(|index| i32::try_from(index).map_err(|_| invalid("device ordinal overflow")))
            .collect::<NGResult<Vec<_>>>()?;
        let point_ids = (1..=mapping.page.points.len())
            .map(|index| i32::try_from(index).map_err(|_| invalid("point ordinal overflow")))
            .collect::<NGResult<Vec<_>>>()?;
        let topology = candidate(&request, &mapping.page, 1, &device_ids, &point_ids)?;
        self.runtime
            .validate_channel_configuration(&topology.channel, &topology.devices)
            .map_err(|error| invalid(&error.to_string()))?;
        let request_json = serde_json::to_string(&request)?;
        Ok(PreparedPublication {
            request,
            mapping,
            identity: snapshot.identity,
            preview_digest,
            configuration: snapshot.configuration,
            device_ids: identities.0,
            point_ids: identities.1,
            removed: identities.2,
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
        deadline: std::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
    ) -> NGResult<()> {
        let devices = (1..=proposal.mapping.page.devices.len())
            .map(|index| i32::try_from(index).map_err(|_| invalid("device ordinal overflow")))
            .collect::<NGResult<Vec<_>>>()?;
        let points = (1..=proposal.mapping.page.points.len())
            .map(|index| i32::try_from(index).map_err(|_| invalid("point ordinal overflow")))
            .collect::<NGResult<Vec<_>>>()?;
        let topology = candidate(
            &proposal.request,
            &proposal.mapping.page,
            1,
            &devices,
            &points,
        )?;
        match &proposal.prepared {
            Some(prepared) => {
                self.runtime
                    .verify_channel_materials(&topology.channel, prepared, deadline, cancel)
                    .await?
            }
            None => {
                proposal.prepared = self
                    .runtime
                    .prepare_channel_materials(&topology.channel, deadline, cancel)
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
            sampled_at: chrono::Utc::now(),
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
        let (count, bytes) = tokio::time::timeout(
            Duration::from_millis(250),
            EngineeringPublicationRepository::usage(&self.db),
        )
        .await
        .ok()?
        .ok()?;
        Some(EngineeringPublicationUsage {
            sampled_at: chrono::Utc::now(),
            used_count: QuotaAmount(count),
            used_bytes: QuotaAmount(bytes),
        })
    }

    pub(super) async fn commit_publication(
        &self,
        mut proposal: PreparedPublication,
        context: Option<&ng_gateway_models::web::input::RequestInput<()>>,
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
        let transaction = self.db.begin().await?;
        let result = self
            .publication_transaction(&transaction, &proposal, &original, &mut permits, receiving)
            .await;
        let (desired, publication) = match result {
            Ok(result) => result,
            Err(error) => {
                transaction.rollback().await?;
                return Err(error);
            }
        };
        if let Err(error) = super::check_input(context) {
            transaction.rollback().await?;
            return Err(error);
        }
        transaction.commit().await?;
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

    async fn publication_transaction(
        &self,
        transaction: &DatabaseTransaction,
        proposal: &PreparedPublication,
        original: &BTreeSet<i32>,
        permits: &mut Vec<OwnedRwLockWriteGuard<()>>,
        receiving: &Shared<DataLease>,
    ) -> NGResult<(Vec<super::DesiredActivation>, EngineeringPublicationRecord)> {
        // This first SQL write shares the durable physical-control writer fence.
        let routes = ControlAuthorityRepository::guard_configuration_channels(
            transaction,
            original,
            receiving,
        )
        .await
        .map_err(|error| error.into_received_configuration_error(receiving))?;
        let (principal, policy_revision) = proposal
            .authorization
            .as_ref()
            .ok_or_else(|| invalid("engineering publication has no authorization witness"))?;
        AuthIdentityRepository::guard_authorized_session(transaction, principal, *policy_revision)
            .await?;
        let snapshot = self
            .publication_snapshot(transaction, &proposal.request, &proposal.settings)
            .await?;
        if snapshot.identity != proposal.identity
            || preview_digest(
                &proposal.request,
                &proposal.mapping.page,
                snapshot.topology.as_ref(),
                &snapshot.identity,
                proposal.settings.max_mapping_bytes,
            )? != proposal.preview_digest
        {
            return Err(conflict(
                "engineering preview is stale in the writer transaction",
            ));
        }
        proposal.check_device_names(transaction).await?;
        if EngineeringAssetRepository::get(transaction, proposal.mapping.page.digest)
            .await?
            .is_none()
        {
            return Err(conflict("durable engineering source is absent"));
        }
        let (retained_devices, retained_points, removed) =
            identities(snapshot.topology.as_ref(), &proposal.mapping.page)?;
        let removed_devices = removed
            .iter()
            .filter(|entry| entry.kind == "device")
            .map(|entry| entry.id)
            .collect::<Vec<_>>();
        ControlAuthorityRepository::remove_routes(
            transaction,
            &removed_devices,
            &proposal.published_by,
            "Device route removed by reviewed engineering publication",
            &self.control_capacity,
            receiving,
        )
        .await
        .map_err(|error| error.into_received_configuration_error(receiving))?;
        let channel_id = if let Some(prior) = snapshot.topology.as_ref() {
            prior.channel.id
        } else {
            // These provisional report IDs remain private to this transaction and
            // are replaced by allocated row IDs before strict validation/commit.
            let provisional = (1..=proposal.mapping.page.points.len())
                .map(|index| i32::try_from(index).map_err(|_| invalid("point ordinal overflow")))
                .collect::<NGResult<Vec<_>>>()?;
            let mut channel =
                candidate_channel(&proposal.request, &proposal.mapping.page, 0, &provisional)?
                    .into_active_model();
            channel.id = Default::default();
            let id = channel.insert(transaction).await?.id;
            permits.push(
                self.gates.lock_for(id).try_write_owned().map_err(|_| {
                    conflict("new engineering channel already has an operation owner")
                })?,
            );
            ChannelConfigurationRepository::insert_initial(transaction, id)
                .await
                .map_err(configuration_error)?;
            id
        };
        // Remove only reviewed missing rows. Matching domain/key identities survive revisions.
        for entry in &removed {
            match entry.kind.as_str() {
                "point" => {
                    PointRepository::delete_by_ids(vec![entry.id], Some(transaction)).await?;
                }
                "action" => {
                    ActionRepository::delete_by_ids(vec![entry.id], Some(transaction)).await?;
                }
                "device" => {}
                _ => return Err(invalid("unknown engineering removal role")),
            }
        }
        if !removed_devices.is_empty() {
            DeviceRepository::delete_by_ids(removed_devices, Some(transaction)).await?;
        }
        let mut device_ids = Vec::with_capacity(proposal.mapping.page.devices.len());
        for (index, mapped) in proposal.mapping.page.devices.iter().enumerate() {
            let row = device::Model {
                id: retained_devices[index].unwrap_or_default(),
                channel_id,
                device_name: publication_device_name(&proposal.mapping.page, index)?.to_owned(),
                device_type: "IEC61850".into(),
                status: Status::Enabled,
                driver_config: Some(json!({"logicalDevice":mapped.domain})),
            };
            let id = match retained_devices[index] {
                Some(id) => {
                    row.into_active_model()
                        .reset_all()
                        .update(transaction)
                        .await?;
                    id
                }
                None => {
                    let mut active = row.into_active_model();
                    active.id = Default::default();
                    active.insert(transaction).await?.id
                }
            };
            device_ids.push(id);
        }
        let mut point_ids = Vec::with_capacity(proposal.mapping.page.points.len());
        for (index, mapped) in proposal.mapping.page.points.iter().enumerate() {
            let device_id = *device_ids
                .get(mapped.device_index)
                .ok_or_else(|| invalid("compiled point device ordinal is absent"))?;
            let row = candidate_point(
                mapped,
                retained_points[index].unwrap_or_default(),
                device_id,
            );
            let id = match retained_points[index] {
                Some(id) => {
                    row.into_active_model()
                        .reset_all()
                        .update(transaction)
                        .await?;
                    id
                }
                None => {
                    let mut active = row.into_active_model();
                    active.id = Default::default();
                    active.insert(transaction).await?.id
                }
            };
            point_ids.push(id);
        }
        let channel = candidate_channel(
            &proposal.request,
            &proposal.mapping.page,
            channel_id,
            &point_ids,
        )?;
        let mut active = channel.into_active_model().reset_all();
        active.id = Set(channel_id);
        active.update(transaction).await?;
        ControlAuthorityRepository::invalidate_changed_configuration_routes(
            transaction,
            &routes,
            &proposal.published_by,
            &self.control_capacity,
            receiving,
        )
        .await
        .map_err(|error| error.into_received_configuration_error(receiving))?;
        let created = if snapshot.topology.is_none() {
            BTreeSet::from([channel_id])
        } else {
            BTreeSet::new()
        };
        let desired = self
            .validate_desired(
                transaction,
                &BTreeSet::from([channel_id]),
                &created,
                &BTreeMap::from([(
                    if created.contains(&channel_id) {
                        0
                    } else {
                        channel_id
                    },
                    proposal.prepared.clone(),
                )]),
            )
            .await?;
        let revision = desired
            .first()
            .ok_or_else(|| invalid("publication has no validated desired topology"))?
            .revision;
        let publication = EngineeringPublicationRecord {
            channel_id,
            desired_revision: revision.to_string(),
            base_revision: snapshot.configuration.map(|view| view.desired_revision),
            source_digest: proposal.mapping.page.digest,
            preview_digest: proposal.preview_digest,
            published_by: proposal.published_by.clone(),
            created_at: chrono::Utc::now(),
        };
        let admission = EngineeringPublicationRepository::insert(
            transaction,
            &publication,
            &proposal.request_json,
            proposal.request.acquisition.contract(),
            &publication_dependencies(&proposal.mapping.page),
            &self.publication_limits,
        )
        .await?;
        let refusal = match admission {
            PublicationInsert::Inserted => None,
            PublicationInsert::CountLimit => Some(&self.publication_count_refusals),
            PublicationInsert::ByteLimit => Some(&self.publication_byte_refusals),
        };
        if let Some(counter) = refusal {
            let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
                Some(previous.saturating_add(1))
            });
            return Err(NGError::ResourceExhausted(
                "durable engineering publication count/bytes".into(),
            ));
        }
        if self.before_commit_stop.is_cancelled() {
            return Err(stopping());
        }
        Ok((desired, publication))
    }
}

fn validate_request(request: &PublicationRequest) -> NGResult<()> {
    let channel = &request.channel;
    let (protocol, report) = match &request.acquisition {
        PublicationAcquisition::Mms { mapping, contract } => {
            contract.validate()?;
            ("mms", !mapping.reports.is_empty())
        }
        PublicationAcquisition::Goose { mapping } => {
            if mapping.sources.is_empty() || mapping.points.is_empty() {
                return Err(invalid(
                    "GOOSE publication requires complete source/point intent",
                ));
            }
            ("goose", true)
        }
    };
    if channel.name.is_empty()
        || channel.name.len() > 256
        || channel.name.chars().any(char::is_control)
        || channel.driver_id <= 0
        || report && channel.period.is_some()
        || !report && channel.period.is_none_or(|period| period == 0)
    {
        return Err(invalid(
            "engineering channel name, driver or acquisition period is invalid",
        ));
    }
    if matches!(request.target,PublicationTarget::Replace {channel_id,..} if channel_id<=0) {
        return Err(invalid("engineering channel identity must be positive"));
    }
    let config = channel
        .connection_config
        .as_object()
        .ok_or_else(|| invalid("engineering connection configuration must be an object"))?;
    if config.get("protocol").and_then(Value::as_str) != Some(protocol) {
        return Err(invalid(
            "connection protocol contradicts complete publication acquisition",
        ));
    }
    let (allowed, required): (&[&str], &[&str]) = match &request.acquisition {
        PublicationAcquisition::Mms { .. } => (
            &["protocol", "transport", "association", "limits"],
            &["transport", "association"],
        ),
        PublicationAcquisition::Goose { .. } => (
            &[
                "protocol",
                "capture",
                "limits",
                "initializationTimeoutMs",
                "shutdownTimeoutMs",
                "healthIntervalMs",
            ],
            &[
                "capture",
                "limits",
                "initializationTimeoutMs",
                "shutdownTimeoutMs",
                "healthIntervalMs",
            ],
        ),
    };
    if config.keys().any(|key| !allowed.contains(&key.as_str()))
        || required.iter().any(|key| !config.contains_key(*key))
    {
        return Err(invalid(
            "engineering connection policy has missing or foreign protocol fields/source overrides",
        ));
    }
    Ok(())
}

type IdentityPlan = (
    Vec<Option<i32>>,
    Vec<Option<i32>>,
    Vec<RemovedEngineeringEntity>,
);
fn identities(
    prior: Option<&ChannelTopology>,
    mapping: &PublicationMapping,
) -> NGResult<IdentityPlan> {
    let mut devices = BTreeMap::new();
    if let Some(prior) = prior {
        for (device, points, _) in &prior.devices {
            if let Some(domain) = device
                .driver_config
                .as_ref()
                .and_then(|config| config["logicalDevice"].as_str())
            {
                if devices.insert(domain, (device, points)).is_some() {
                    return Err(invalid("existing engineering device domain is ambiguous"));
                }
            }
        }
    }
    let device_ids = mapping
        .devices
        .iter()
        .map(|device| devices.get(device.domain.as_str()).map(|(row, _)| row.id))
        .collect::<Vec<_>>();
    let mut point_ids = Vec::with_capacity(mapping.points.len());
    for point in &mapping.points {
        let device = mapping
            .devices
            .get(point.device_index)
            .ok_or_else(|| invalid("mapping device ordinal is absent"))?;
        point_ids.push(
            devices
                .get(device.domain.as_str())
                .and_then(|(_, points)| points.iter().find(|row| row.key == point.key))
                .map(|row| row.id),
        );
    }
    let kept_devices = device_ids
        .iter()
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>();
    let kept_points = point_ids.iter().flatten().copied().collect::<BTreeSet<_>>();
    let mut removed = Vec::new();
    if let Some(prior) = prior {
        for (device, points, actions) in &prior.devices {
            for point in points {
                if !kept_points.contains(&point.id) {
                    removed.push(RemovedEngineeringEntity {
                        kind: "point".into(),
                        id: point.id,
                        name: point.name.clone(),
                    });
                }
            }
            for action in actions {
                removed.push(RemovedEngineeringEntity {
                    kind: "action".into(),
                    id: action.id,
                    name: action.name.clone(),
                });
            }
            if !kept_devices.contains(&device.id) {
                removed.push(RemovedEngineeringEntity {
                    kind: "device".into(),
                    id: device.id,
                    name: device.device_name.clone(),
                });
            }
        }
    }
    Ok((device_ids, point_ids, removed))
}

fn candidate(
    request: &PublicationRequest,
    mapping: &PublicationMapping,
    channel_id: i32,
    device_ids: &[i32],
    point_ids: &[i32],
) -> NGResult<ChannelTopology> {
    let channel = candidate_channel(request, mapping, channel_id, point_ids)?;
    let mut devices = Vec::with_capacity(mapping.devices.len());
    for (index, mapped) in mapping.devices.iter().enumerate() {
        let id = *device_ids
            .get(index)
            .ok_or_else(|| invalid("candidate device ordinal is absent"))?;
        devices.push((
            device::Model {
                id,
                channel_id,
                device_name: publication_device_name(mapping, index)?.to_owned(),
                device_type: "IEC61850".into(),
                status: Status::Enabled,
                driver_config: Some(json!({"logicalDevice":mapped.domain})),
            },
            Vec::new(),
            Vec::new(),
        ));
    }
    for (index, mapped) in mapping.points.iter().enumerate() {
        let id = *point_ids
            .get(index)
            .ok_or_else(|| invalid("candidate point ordinal is absent"))?;
        let (device, points, _) = devices
            .get_mut(mapped.device_index)
            .ok_or_else(|| invalid("candidate point device ordinal is absent"))?;
        points.push(candidate_point(mapped, id, device.id));
    }
    Ok(ChannelTopology { channel, devices })
}

fn candidate_point(
    mapped: &ng_gateway_models::domain::engineering::MappedPoint,
    id: i32,
    device_id: i32,
) -> point::Model {
    point::Model {
        id,
        device_id,
        name: mapped.name.clone(),
        key: mapped.key.clone(),
        r#type: mapped.r#type,
        data_type: mapped.data_type,
        access_mode: mapped.access_mode,
        unit: mapped.unit.clone(),
        min_value: None,
        max_value: None,
        transform_data_type: None,
        transform_scale: None,
        transform_offset: None,
        transform_negate: false,
        driver_config: mapped.driver_config.clone(),
    }
}

fn candidate_channel(
    request: &PublicationRequest,
    mapping: &PublicationMapping,
    id: i32,
    point_ids: &[i32],
) -> NGResult<channel::Model> {
    let mut config = request
        .channel
        .connection_config
        .as_object()
        .ok_or_else(|| invalid("connection configuration is not an object"))?
        .clone();
    let collection_type = match &mapping.acquisition {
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
    Ok(channel::Model {
        id,
        driver_id: request.channel.driver_id,
        name: request.channel.name.clone(),
        collection_type,
        period: request.channel.period,
        report_type: request.channel.report_type,
        status: request.channel.status,
        connection_policy: serde_json::to_value(&request.channel.connection_policy)?,
        driver_config: Value::Object(config),
    })
}

#[derive(Serialize)]
struct PreviewEvidence<'a> {
    version: u8,
    request: &'a PublicationRequest,
    mapping: &'a PublicationMapping,
    prior: Option<&'a ChannelTopology>,
    artifact: &'a DriverArtifactIdentity,
}
struct HashWriter {
    hash: Sha256,
    remaining: usize,
}
impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other("engineering preview hash exceeds its byte budget"))?;
        self.hash.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn preview_digest(
    request: &PublicationRequest,
    mapping: &PublicationMapping,
    prior: Option<&ChannelTopology>,
    identity: &DriverArtifactIdentity,
    maximum: usize,
) -> NGResult<AssetDigest> {
    let mut writer = HashWriter {
        hash: Sha256::new(),
        remaining: maximum,
    };
    writer
        .hash
        .update(b"ng-gateway-iec61850-engineering-publication\0");
    serde_json::to_writer(
        &mut writer,
        &PreviewEvidence {
            version: 1,
            request,
            mapping,
            prior,
            artifact: identity,
        },
    )
    .map_err(|error| NGError::ResourceExhausted(error.to_string()))?;
    Ok(AssetDigest::from(<[u8; 32]>::from(writer.hash.finalize())))
}
fn invalid(message: &str) -> NGError {
    NGError::ConfigurationError(message.into())
}
fn conflict(message: &str) -> NGError {
    NGError::ConfigurationConflict(message.into())
}

/// Every source/namespace/supporting immutable original remains owned by the exact published revision.
fn publication_dependencies(mapping: &PublicationMapping) -> Vec<AssetDigest> {
    match &mapping.acquisition {
        CompiledAcquisition::Mms { .. } => Vec::new(),
        CompiledAcquisition::Goose { sources, .. } => sources
            .iter()
            .flat_map(|source| source.dependencies.iter().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
    }
}

/// Business identity is independent of a protocol domain; no generated alias is used for a GOOSE group.
fn publication_device_name(mapping: &PublicationMapping, index: usize) -> NGResult<&str> {
    match &mapping.acquisition {
        CompiledAcquisition::Mms { .. } => mapping
            .devices
            .get(index)
            .map(|device| device.domain.as_str()),
        CompiledAcquisition::Goose { device_names, .. } => {
            device_names.get(index).map(String::as_str)
        }
    }
    .ok_or_else(|| invalid("complete publication device identity is absent"))
}
