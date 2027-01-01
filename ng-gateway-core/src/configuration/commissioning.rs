//! A prepared device change joins the original configuration supervisor and activation gates.

use super::{
    check_input, diagnostic, overloaded, stopping, CommittedChange, ConfigurationCoordinator,
    DesiredActivation, HeldTopology, Operation, UnconfirmedConfiguration,
};
use crate::{
    commissioning::verification::{self, Pending},
    southward::{
        topology::{topology_validation_error, ValidatedChannelConfiguration},
        InstalledAttempt,
    },
};
use ng_gateway_domain::{
    domain::{
        commissioning::{
            invalid,
            publication::{Activation, Confirmation, IntentDigest, Preview, ReviewContext},
            verification::{Recheck, RunId, Start},
            Authority, DraftVersion,
        },
        configuration::{edit::Submission as EditSubmission, InstalledProjection},
        control::access::SetAccess,
    },
    error::{NGError, NGResult},
    ports::{
        channel_activation::{ActivationProgress, ActivationUpdate, Attempt},
        commissioning::{Candidate, CommissioningStore, Submission},
        configuration_write::ConfigurationCommitAuthority,
        topology::ChannelInput,
    },
    web::input::RequestInput,
};
use ng_gateway_models::identity::ConfigurationRevision;
use ng_gateway_sdk::ingress::IngressGeneration;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    mem,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    sync::{oneshot::Sender, OwnedSemaphorePermit},
    time::{sleep, Instant},
};
use tracing::warn;
use uuid::Uuid;

/// The queue owns the original draft claim even when the HTTP future is dropped.
/// An explicit cancel from a second waiter cannot overtake an admitted change.
#[derive(Serialize)]
#[serde(transparent)]
pub(crate) struct ApprovedEdit {
    pub command: EditSubmission,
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
                Some(current.ingress.installed(current.configuration_revision)?)
            }
        };
        Ok(ReviewContext {
            authority,
            version,
            boot,
            driver,
            installed,
            in_session: in_session && installed.is_some_and(InstalledProjection::has_session),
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
            feedback,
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
            validated.verify_feedback(&feedback)?;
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
        installed: InstalledProjection,
    ) -> NGResult<()> {
        let id = validated.channel_id();
        self.runtime.runtime.index.publish_grants(id, None);
        let (previous, expected) = installed.extending(
            id.try_into()?,
            ConfigurationRevision::try_from(revision)
                .map_err(|_| invalid("invalid published revision"))?,
        )?;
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
            let _install = self.runtime.runtime.index.install.write().await;
            self.runtime
                .extend_reads(validated, previous.into(), revision, expected, registration)
        };
        match result {
            Ok(()) => {
                self.confirm_installation(attempt, Some(expected), ready)
                    .await?;
            }
            Err(error) => {
                // A native failure returned after the host callback has switched the
                // table cannot prove the driver's mapping. Fence ambiguous samples
                // without opening another connection. A pre-switch failure leaves
                // the old read-only association untouched.
                let switched = self
                    .runtime
                    .get_channel(id)
                    .is_some_and(|channel| channel.configuration_revision == revision);
                let summary = if switched {
                    let retired = self.runtime.revoke_channel_ingress(id);
                    diagnostic(&format!("native read mapping unconfirmed after publication: {error}, ingress fence: {retired:?}"))
                } else {
                    diagnostic(&format!(
                        "local read projection failed before publication: {error}"
                    ))
                };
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
            feedback,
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
            let check = ChannelInput {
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
        validated.verify_feedback(&feedback)?;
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
                        _channel_guards: mem::take(&mut permits),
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
    /// The admitted configuration worker keeps the channel's exclusive gate and
    /// the verification window through all automatic attempts. A blocked claim
    /// stays on the same installation after this worker returns.
    pub(super) async fn confirm_installation(
        &self,
        owner: Attempt,
        association: Option<IngressGeneration>,
        ready: Option<Sender<()>>,
    ) -> NGResult<()> {
        let topology = self
            .runtime
            .get_channel(owner.channel_id)
            .and_then(|channel| channel.ingress.load_state_full())
            .ok_or(NGError::ServiceUnavailable)?
            .activation_generation;
        let claim = InstalledAttempt {
            owner,
            topology,
            association,
            retry_required: false,
        };
        {
            let mut channel = self
                .runtime
                .runtime
                .index
                .channels
                .get_mut(&owner.channel_id)
                .ok_or(NGError::ServiceUnavailable)?;
            if channel.configuration_revision != owner.revision
                || channel.confirmation.is_some()
                || !channel.is_enabled()
            {
                return Err(NGError::ConfigurationConflict(
                    "installation already superseded".into(),
                ));
            }
            channel.confirmation = Some(claim);
        }
        self.finish_installation(claim).await?;
        verification::activate(ready);
        Ok(())
    }

    pub(super) async fn retry_confirmation(&self, id: i32, revision: u64) -> NGResult<()> {
        let _permits = self.exclusive_channels(&[id].into_iter().collect()).await?;
        let claim = self
            .runtime
            .get_channel(id)
            .and_then(|channel| channel.confirmation)
            .filter(|claim| claim.owner.revision == revision)
            .ok_or_else(|| {
                NGError::ConfigurationConflict("no installed attempt for this revision".into())
            })?;
        self.finish_installation(claim).await
    }

    fn check_installed(&self, claim: InstalledAttempt) -> NGResult<()> {
        let channel = self
            .runtime
            .get_channel(claim.owner.channel_id)
            .ok_or(NGError::ServiceUnavailable)?;
        if channel.confirmation != Some(claim)
            || channel.configuration_revision != claim.owner.revision
            || !channel.is_enabled()
        {
            return Err(NGError::ConfigurationConflict(
                "installed activation owner changed".into(),
            ));
        }
        let ingress = Arc::clone(&channel.ingress);
        drop(channel);
        if !ingress
            .owns_installation(claim.association, claim.topology)
            .map_err(|_| NGError::ServiceUnavailable)?
        {
            return Err(NGError::ConfigurationConflict(
                "installed projection was retired".into(),
            ));
        }
        Ok(())
    }

    /// With the exclusive channel permit held, recover only a terminal
    /// retirement that matches both the in-memory claim and the durable owner.
    /// A merely blocked installation must remain available for confirmation.
    pub(super) async fn require_released_installation(&self, id: i32) -> NGResult<()> {
        let Some(claim) = self.runtime.get_channel(id).and_then(|c| c.confirmation) else {
            return Ok(());
        };
        if claim.retry_required
            && matches!(
                self.check_installed(claim),
                Err(NGError::ConfigurationConflict(_))
            )
            && self.activation_store.progress(claim.owner).await? == ActivationProgress::Failed
        {
            if let Some(mut channel) = self.runtime.runtime.index.channels.get_mut(&id) {
                if channel.confirmation == Some(claim) {
                    channel.confirmation = None;
                    return Ok(());
                }
            }
        }
        Err(NGError::ConfigurationConflict(
            "confirm the installed revision before changing this channel".into(),
        ))
    }

    async fn finish_installation(&self, claim: InstalledAttempt) -> NGResult<()> {
        let owner = claim.owner;
        let id = owner.channel_id;
        let deadline = Instant::now() + Duration::from_millis(self.settings.start_timeout_ms());
        let mut delay = Duration::from_millis(20);
        let result = loop {
            match self.confirm_once(claim).await {
                Ok(()) => return Ok(()),
                Err(cause) => {
                    if matches!(cause, NGError::ConfigurationConflict(_))
                        || Instant::now() + delay >= deadline
                        || self.before_commit_stop.is_cancelled()
                    {
                        break cause;
                    }
                    warn!(channel_id=id, revision=owner.revision, attempt=owner.number,
                        %cause, "Retrying only the installation confirmation");
                    tokio::select! {
                        _ = self.before_commit_stop.cancelled() => break cause,
                        _ = sleep(delay) => {}
                    }
                    delay = (delay * 2).min(Duration::from_secs(1));
                }
            }
        };
        let retired = matches!(
            self.check_installed(claim),
            Err(NGError::ConfigurationConflict(_))
        );
        let summary = diagnostic(&format!("installation acknowledgement blocked: {result}"));
        let state = if retired {
            ActivationUpdate::Retired(owner, &summary)
        } else {
            ActivationUpdate::PublicationBlocked(owner, &summary)
        };
        let retired_ack = match self
            .activation_store
            .update(id, owner.revision, state)
            .await
        {
            Ok(receipt) => retired && receipt == owner,
            Err(cause) => {
                warn!(channel_id=id,%cause,"Recovering installation acknowledgement from its original attempt");
                retired
                    && matches!(
                        self.activation_store.progress(owner).await,
                        Ok(ActivationProgress::Failed)
                    )
            }
        };
        if let Some(mut channel) = self.runtime.runtime.index.channels.get_mut(&id) {
            if channel.confirmation == Some(claim) {
                channel.confirmation = (!retired_ack).then_some(InstalledAttempt {
                    retry_required: true,
                    ..claim
                });
            }
        }
        self.bus.notify_lifecycle();
        Err(result)
    }

    /// No physical activation, request replay or sleeping while holding the
    /// publication lock. If Active committed but the reply was lost, matching
    /// both receipts is sufficient proof and no terminal write is repeated.
    async fn confirm_once(&self, claim: InstalledAttempt) -> NGResult<()> {
        let owner = claim.owner;
        let id = owner.channel_id;
        self.check_installed(claim)?;
        let proof = self.activation_store.progress(owner).await?;
        match proof {
            ActivationProgress::Active
            | ActivationProgress::Confirming
            | ActivationProgress::AwaitingGrants => {}
            ActivationProgress::Installing | ActivationProgress::Blocked => {
                self.activation_store
                    .update(id, owner.revision, ActivationUpdate::Confirming(owner))
                    .await?;
            }
            ActivationProgress::Disabled | ActivationProgress::Failed => {
                return Err(NGError::ConfigurationConflict(
                    "installed attempt is no longer open".into(),
                ));
            }
        }
        let _publication = self.runtime.runtime.index.publication.lock().await;
        let grants = self.activation_store.grants(id, owner.revision).await?;
        if u64::from(grants.revision) != owner.revision {
            return Err(NGError::ConfigurationConflict(
                "grant projection changed".into(),
            ));
        }
        self.check_installed(claim)?;
        if proof != ActivationProgress::Active {
            if let Err(cause) = self
                .activation_store
                .update(id, owner.revision, ActivationUpdate::Active(owner))
                .await
            {
                if self.activation_store.progress(owner).await? != ActivationProgress::Active {
                    return Err(cause.into());
                }
            }
        }
        self.check_installed(claim)?;
        let index = &self.runtime.runtime.index;
        // Keep the confirming owner visible until grant publication finishes.
        index.publish_grants(id, Some(grants));
        let cleared = index.channels.get_mut(&id).is_some_and(|mut channel| {
            if channel.confirmation != Some(claim) {
                return false;
            }
            channel.confirmation = None;
            true
        });
        if !cleared {
            index.publish_grants(id, None);
            return Err(NGError::ConfigurationConflict(
                "installation changed during acknowledgement".into(),
            ));
        }
        self.bus.notify_lifecycle();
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
        let id = i32::from(change.request.address.channel_id);
        let _permits = self.channel_permits(&[id].into_iter().collect()).await?;
        let _commit = tokio::select! {
            biased;
            _=self.before_commit_stop.cancelled()=>return Err(stopping()),
            guard=self.commit.lock()=>guard,
        };
        let index = &self.runtime.runtime.index;
        let address = change.request.address;
        // Keep this channel fenced throughout the write. A concurrent app
        // revision or scope change invalidates the fast publication path.
        let applications = *index.publication.lock().await;
        check_input(Some(request))?;
        if let Some(rules) = change
            .request
            .feedback
            .as_ref()
            .filter(|items| !items.is_empty())
        {
            for rule in rules {
                let point = self
                    .runtime
                    .runtime
                    .index
                    .control_point(change.request.address.device_id, &rule.point_key);
                if !point.is_some_and(|entry| {
                    entry.point.readable() && entry.point.feedback_basis() == Some(rule.basis)
                }) {
                    return Err(invalid(
                        "the installed feedback point cannot provide the selected proof",
                    ));
                }
            }
        }
        let result = change
            .store
            .update_access(change.access, change.request)
            .await;
        let publication = index.publication.lock().await;
        let accepted = result.inspect_err(|err| {
            if err.unconfirmed_write().is_some() {
                index.publish_grants(id, None);
            }
        })?;
        if accepted.address != address {
            index.publish_grants(id, None);
            return Err(NGError::ConfigurationConflict(
                "changed control grant target".into(),
            ));
        }
        let revision = u64::from(accepted.revision);
        if self.runtime.get_channel(id).is_some_and(|channel| {
            channel.configuration_revision == revision && channel.is_enabled()
        }) {
            let applied = *publication == applications
                && index
                    .publish_access(&accepted)
                    .inspect_err(|_| index.publish_grants(id, None))?;
            if !applied {
                // Never splice a grant accepted before a concurrent revocation
                // into a newer scope, or use a fenced projection as a baseline.
                let grants = self
                    .activation_store
                    .grants(id, revision)
                    .await
                    .inspect_err(|_| index.publish_grants(id, None))?;
                if grants.revision != accepted.revision {
                    index.publish_grants(id, None);
                    return Err(NGError::ConfigurationConflict(
                        "grant projection changed".into(),
                    ));
                }
                index.publish_grants(id, Some(grants));
            }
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

    pub(super) async fn arm_installed(&self, attempt: Attempt) -> Option<Sender<()>> {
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
