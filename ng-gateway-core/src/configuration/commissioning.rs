//! A prepared device change joins the original configuration supervisor and activation gates.

use super::{
    check_input, diagnostic, overloaded, stopping, CommittedChange, ConfigurationCoordinator,
    DesiredActivation, HeldTopology, Operation, UnconfirmedConfiguration,
};
use crate::{
    commissioning::verification::{self, Pending},
    southward::topology::{topology_validation_error, ValidatedChannelConfiguration},
};
use ng_gateway_domain::{
    domain::commissioning::{
        invalid,
        publication::{Activation, Confirmation, IntentDigest, Preview, ReviewContext},
        verification::{Recheck, RunId, Start},
        Authority, DraftVersion,
    },
    domain::configuration::edit,
    domain::control::access::SetAccess,
    error::{NGError, NGResult},
    ports::{
        channel_activation::{ActivationUpdate, Attempt},
        commissioning::{Candidate, CommissioningStore, Submission},
        configuration_write::ConfigurationCommitAuthority,
    },
    web::input::RequestInput,
};
use ng_gateway_sdk::ingress::{IngressGeneration, SampleIngress};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};
use tokio::sync::{oneshot, OwnedSemaphorePermit};
use tracing::warn;
use uuid::Uuid;

/// The queue owns the original draft claim even when the HTTP future is dropped.
/// An explicit cancel from a second waiter cannot overtake an admitted change.
#[derive(Serialize)]
#[serde(transparent)]
pub(crate) struct ApprovedEdit {
    pub command: edit::Submission,
    #[serde(skip)]
    pub _claim: Arc<()>,
    #[serde(skip)]
    pub _permit: OwnedSemaphorePermit,
}

/// The small request and its complete, admitted SQL projection have separate
/// owners. Activation retains only the independently charged runtime models.
#[derive(Serialize)]
pub(crate) struct Approved {
    #[serde(skip)]
    pub context: ReviewContext,
    #[serde(skip)]
    pub candidate: Candidate,
    pub confirmation: Confirmation,
    pub intent_digest: IntentDigest,
    #[serde(skip)]
    pub _draft: Arc<()>,
    #[serde(skip)]
    pub _permit: OwnedSemaphorePermit,
}

impl ConfigurationCoordinator {
    /// Bind the original driver artifact, connection and live ingress epochs into the preview.
    pub(crate) fn review_context(
        &self,
        authority: Authority,
        version: DraftVersion,
        boot: Uuid,
        driver_id: i32,
        channel: Option<i32>,
    ) -> NGResult<ReviewContext> {
        if self.before_commit_stop.is_cancelled() {
            return Err(stopping());
        }
        let registration = self
            .runtime
            .southward_registry
            .get(&driver_id)
            .map(|item| Arc::clone(item.value()))
            .ok_or_else(|| invalid("selected driver must be installed before review"))?;
        let driver = registration.identity().clone();
        driver
            .validate()
            .map_err(|_| invalid("invalid loaded driver identity"))?;
        let current = channel.and_then(|id| {
            self.runtime
                .runtime
                .index
                .channels
                .get(&id)
                .map(|item| item.value().clone())
        });
        let in_session = current.as_ref().is_some_and(|channel| {
            channel.state.phase.is_connected()
                && channel.is_enabled()
                && !channel.config.collectable()
        }) && registration.can_extend_reads()?;
        let installed = match current {
            None => None,
            Some(current) => {
                if !Arc::ptr_eq(&registration, &current.registration) {
                    return Err(NGError::ConfigurationConflict(
                        "the installed driver instance is changing".into(),
                    ));
                }
                let generation = current.ingress.generation().ok();
                Some((
                    current.configuration_revision,
                    generation.map_or(0, |v| v.config_epoch),
                    generation.map_or(0, |v| v.session_epoch),
                ))
            }
        };
        Ok(ReviewContext {
            authority,
            version,
            boot,
            driver,
            installed,
            in_session,
        })
    }

    /// Reject stale previews after registration, configuration or connection identity changes.
    fn verify_review(
        &self,
        context: &ReviewContext,
        driver: i32,
        channel: Option<i32>,
    ) -> NGResult<()> {
        let now = self.review_context(
            context.authority,
            context.version,
            context.boot,
            driver,
            channel,
        )?;
        if now.driver != context.driver
            || now.installed != context.installed
            || now.in_session != context.in_session
        {
            return Err(NGError::ConfigurationConflict(
                "runtime or driver changed since the review".into(),
            ));
        }
        Ok(())
    }

    /// A preview may expose conflicts for correction, but cannot authorize an invalid native model.
    pub(crate) async fn review(
        &self,
        context: ReviewContext,
        candidate: Candidate,
    ) -> NGResult<Preview> {
        let Candidate {
            history_bytes: _,
            preview,
            material,
            topology,
            writer: _,
            credit: _credit,
        } = candidate;
        if preview.impact.conflict_count == 0 {
            let driver = topology.channel.driver_id;
            let channel = preview.impact.desired.map(|_| topology.channel.channel_id);
            let prepared = self
                .runtime
                .prepare_channel_materials(
                    material,
                    self.material_deadline()?,
                    self.before_commit_stop.child_token(),
                )
                .await?;
            let mut validated = self
                .runtime
                .validate_staged_topology(topology)
                .map_err(topology_validation_error)?;
            validated.attach_materials(prepared)?;
            self.verify_review(&context, driver, channel)?;
        }
        Ok(preview)
    }

    pub(crate) async fn commission(
        self: &Arc<Self>,
        change: RequestInput<Approved>,
    ) -> RequestInput<NGResult<()>> {
        let operation = match change.boxed().transpose() {
            Ok(value) => value.map(Operation::Commission),
            Err(error) => return error.map(|_| Err(overloaded())),
        };
        self.submit_input(operation).await
    }

    /// Both maintenance and directory extensions use the same activation attempt
    /// and the same session gate. A failure never falls back to reconnect.
    pub(super) async fn install_extension(
        &self,
        validated: ValidatedChannelConfiguration,
        revision: u64,
        (previous, config_epoch, session_epoch): (u64, u64, u64),
    ) -> NGResult<()> {
        let id = validated.channel_id();
        let expected = IngressGeneration {
            config_epoch,
            session_epoch,
        };
        let attempt = self
            .activation_store
            .update(id, revision, ActivationUpdate::Activating)
            .await?;
        let (registration, ready) = match self.automatic(attempt).await {
            Some(Pending {
                registration,
                ready,
                ..
            }) => (Some(registration), Some(ready)),
            None => (None, None),
        };
        let result = {
            let _install = self.install.lock().await;
            self.runtime
                .extend_reads(validated, previous, revision, expected, registration)
        };
        match result {
            Ok(()) => {
                self.acknowledge_activation(attempt).await?;
                verification::activate(ready);
            }
            Err(error) => {
                let summary = diagnostic(&format!("local read projection failed: {error}"));
                self.activation_store
                    .update(id, revision, ActivationUpdate::Failed(attempt, &summary))
                    .await?;
            }
        }
        Ok(())
    }

    /// Native conversion and file preparation run before the short ordered commit section.
    pub(super) async fn install_approved(
        &self,
        approved: Approved,
        request: &RequestInput<()>,
    ) -> NGResult<()> {
        let Approved {
            context,
            candidate,
            confirmation,
            intent_digest,
            _draft,
            _permit,
        } = approved;
        let Candidate {
            history_bytes: _,
            preview,
            material,
            topology,
            writer,
            credit: projection_credit,
        } = candidate;
        let id = topology.channel.channel_id;
        let driver = topology.channel.driver_id;
        let destination = self.destination(&topology.channel)?;
        let channel = preview.impact.desired.map(|_| id);
        let activation = preview.impact.activation;
        drop(preview);
        let prepared = self
            .runtime
            .prepare_channel_materials(
                material,
                self.material_deadline()?,
                self.before_commit_stop.child_token(),
            )
            .await?;
        if let Some(resources) = &prepared {
            let channel = &topology.channel;
            let model = channel
                .model
                .as_ref()
                .map_err(|_| invalid("invalid reviewed channel"))?;
            let check = ng_gateway_domain::ports::topology::ChannelInput {
                channel_id: channel.channel_id,
                driver_id: channel.driver_id,
                status: channel.status,
                model: Ok(model.clone()),
            };
            self.runtime
                .verify_channel_materials(
                    check,
                    resources,
                    self.material_deadline()?,
                    self.before_commit_stop.child_token(),
                )
                .await?;
        }
        let mut validated = self
            .runtime
            .validate_staged_topology(topology)
            .map_err(topology_validation_error)?;
        validated.attach_materials(prepared)?;
        if matches!(activation, Activation::Metadata) {
            return Err(NGError::ConfigurationConflict(
                "the reviewed driver cannot guarantee a live update".into(),
            ));
        }
        let mut permits = self.channel_permits(&[id].into_iter().collect()).await?;
        let commit = tokio::select! {
            biased;
            _=self.before_commit_stop.cancelled()=>return Err(stopping()),
            guard=self.commit.lock()=>guard,
        };
        check_input(Some(request))?;
        self.verify_review(&context, driver, channel)?;
        self.lab.require_free(destination)?;
        let input = Submission {
            confirmation,
            intent_digest,
            authority: ConfigurationCommitAuthority {
                request: request.origin().clone(),
                stopping: self.before_commit_stop.clone(),
            },
            receiving: request.storage_credit().clone(),
            control_capacity: self.control_capacity,
            publications: Arc::clone(&self.publications),
        };
        let publication = self.runtime.runtime.index.publication.lock().await;
        check_input(Some(request))?;
        let revision = match writer.commit(input).await {
            Ok(revision) => revision,
            Err(error) => {
                if let Some(receipt) = error.unconfirmed_write() {
                    self.quarantine(UnconfirmedConfiguration {
                        receipt,
                        _topology: HeldTopology::Change {
                            _validated: vec![validated],
                            _materials: BTreeMap::new(),
                        },
                        _channel_guards: std::mem::take(&mut permits),
                        _input: Some(request.storage_credit().clone()),
                        permit: OnceLock::new(),
                    });
                }
                return Err(error);
            }
        };
        drop(publication);
        // The writer has its own original reference through COMMIT, rollback
        // or an ambiguous handoff. No SQL delta or comparison pages are
        // needed to create the driver or to switch a running read projection.
        drop(projection_credit);
        if activation == Activation::InSession {
            drop(commit);
            self.install_extension(
                validated,
                revision,
                context.installed.ok_or(NGError::ServiceUnavailable)?,
            )
            .await?;
            drop(permits);
            return Ok(());
        }
        let affected = vec![id];
        let revoke_errors = self.revoke_all(&affected);
        drop(commit);
        self.activate(CommittedChange {
            desired: vec![DesiredActivation {
                configuration: validated,
                revision,
            }],
            deleted: Vec::new(),
            affected,
            revoke_errors,
            channel_guards: permits,
        })
        .await;
        Ok(())
    }
}

/// Grant writes retain the same channel gate and survive a disconnected HTTP observer.
#[derive(Serialize)]
pub(super) struct GrantChange {
    #[serde(skip)]
    store: Arc<dyn CommissioningStore>,
    #[serde(skip)]
    access: Authority,
    request: SetAccess,
}

impl ConfigurationCoordinator {
    pub(super) async fn acknowledge_activation(&self, attempt: Attempt) -> NGResult<()> {
        let id = attempt.channel_id;
        let _publication = self.runtime.runtime.index.publication.lock().await;
        let grants = self.activation_store.grants(id, attempt.revision).await?;
        self.activation_store
            .update(id, attempt.revision, ActivationUpdate::Active(attempt))
            .await?;
        self.runtime.runtime.index.publish_grants(id, Some(grants));
        Ok(())
    }

    pub(crate) async fn set_access(
        self: &Arc<Self>,
        store: Arc<dyn CommissioningStore>,
        access: Authority,
        request: RequestInput<SetAccess>,
    ) -> RequestInput<NGResult<()>> {
        let input = request.map(|request| GrantChange {
            store,
            access,
            request,
        });
        let operation = match input.boxed().transpose() {
            Ok(change) => change.map(Operation::ControlAccess),
            Err(error) => return error.map(|_| Err(overloaded())),
        };
        self.submit_input(operation).await
    }

    pub(super) async fn apply_grants(
        &self,
        change: GrantChange,
        request: &RequestInput<()>,
    ) -> NGResult<()> {
        let id = change.request.address.channel_id;
        let _permits = self.channel_permits(&[id].into_iter().collect()).await?;
        let _commit = tokio::select! {
            biased;
            _=self.before_commit_stop.cancelled()=>return Err(stopping()),
            guard=self.commit.lock()=>guard,
        };
        let _publication = self.runtime.runtime.index.publication.lock().await;
        check_input(Some(request))?;
        let result = change
            .store
            .update_access(change.access, change.request)
            .await;
        if result
            .as_ref()
            .is_err_and(|err| err.unconfirmed_write().is_some())
        {
            self.runtime.runtime.index.publish_grants(id, None);
        }
        let accepted = result?;
        let revision = u64::try_from(accepted.revision)?;
        let grants = self
            .activation_store
            .grants(id, revision)
            .await
            .inspect_err(|_| {
                self.runtime.runtime.index.publish_grants(id, None);
            })?;
        if self.runtime.get_channel(id).is_some_and(|channel| {
            channel.configuration_revision == revision && channel.is_enabled()
        }) {
            self.runtime.runtime.index.publish_grants(id, Some(grants));
        }
        Ok(())
    }
}

impl ConfigurationCoordinator {
    /// Verification capacity is independent of the authority to start the reviewed collection.
    async fn automatic(&self, attempt: Attempt) -> Option<Pending> {
        let owner = self.verification.get()?;
        match owner.open(Start::Automatic(attempt)).await {
            Ok(window) => window,
            Err(cause) => {
                warn!(channel=attempt.channel_id,revision=attempt.revision,%cause,"Verification window could not be enrolled");
                None
            }
        }
    }

    pub(super) async fn arm_installed(&self, attempt: Attempt) -> Option<oneshot::Sender<()>> {
        let id = attempt.channel_id;
        let store = {
            let installed = self.runtime.get_channel(id)?;
            if !installed.is_enabled() || installed.configuration_revision != attempt.revision {
                return None;
            }
            installed.ingress.require_state_store().ok()?
        };
        let pending = self.automatic(attempt).await?;
        if let Err(cause) = pending.registration.install(&store) {
            warn!(channel=id,%cause,"The verification scope could not be installed");
            return None;
        }
        Some(pending.ready)
    }

    pub(crate) async fn recheck(&self, actor: Authority, request: Recheck) -> NGResult<RunId> {
        request.scope.validate()?;
        let id = request.channel_id;
        if id < 1 {
            return Err(invalid("select a published channel revision"));
        }
        let owner = self.verification.get().ok_or(NGError::ServiceUnavailable)?;
        let _permits = self.channel_permits(&[id].into_iter().collect()).await?;
        let store = {
            let installed = self
                .runtime
                .get_channel(id)
                .ok_or(NGError::ServiceUnavailable)?;
            if !installed.is_enabled()
                || installed.configuration_revision != u64::from(request.revision)
            {
                return Err(NGError::ConfigurationConflict(
                    "that channel revision is not active".into(),
                ));
            }
            installed
                .ingress
                .require_state_store()
                .map_err(|_| NGError::ServiceUnavailable)?
        };
        let pending = owner
            .open(Start::Recheck(actor, request))
            .await?
            .ok_or_else(|| invalid("this change contains no active readable points"))?;
        pending.registration.install(&store)?;
        pending
            .ready
            .send(())
            .map_err(|_| NGError::ServiceUnavailable)?;
        Ok(pending.id)
    }
}
