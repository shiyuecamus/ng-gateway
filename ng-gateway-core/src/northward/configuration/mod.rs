//! Host-owned northward app configuration publication and activation.

use self::capacity::AppConfigurationCapacity;
use super::{bus::NorthwardEventsBus, manager::NGNorthwardManager, router::SubscriptionInfo};
use crate::configuration::PayloadCounter;
use ng_gateway_domain::{
    domain::{
        app::{AppActivation, ChangeAppStatus, NewApp, UpdateApp},
        app_sub::{AppSubSelection, AppSubUpdate, NewAppSub, SubscriptionChange},
        resource_quota::{
            app_configuration::AppConfigurationQuotaSnapshot,
            northward_app_queue::{AppQueueQuotaChangeRequest, AppQueueQuotaPhase},
        },
    },
    enums::common::Status,
    error::{auth::AuthError, NGError, NGResult},
    lifecycle::StartupContext,
    ports::{
        app::{
            AppActivationUpdate, AppConfigurationStore, AppDeletionStore, AppQueueAuthority,
            AppQueueScope, AppQueueStore,
        },
        app_sub::AppSubStore,
        runtime_quotas::QuotaPublicationGrant,
    },
    settings::{Northward, Settings},
    web::input::RequestInput,
};
use ng_gateway_repository::resource_alarm::SqliteQuotaAlarms;
use ng_gateway_runtime::{
    admission::{task::TaskSet, ByteBudget},
    allocation::Shared,
};
use ng_gateway_sdk::northward::model::QueuePolicy;
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::{
    runtime::Handle,
    sync::{oneshot, Mutex},
};
use tokio_util::sync::CancellationToken;

mod capacity;

#[derive(Serialize)]
enum Operation {
    Create {
        create: NewApp,
        start_timeout_ms: u64,
        #[serde(skip)]
        initial_policy_authority: Option<QuotaPublicationGrant>,
    },
    Update {
        update: UpdateApp,
        start_timeout_ms: u64,
    },
    ChangeQueueQuota {
        app_id: i32,
        actor_id: i32,
        request: AppQueueQuotaChangeRequest,
        start_timeout_ms: u64,
        #[serde(skip)]
        grant: QuotaPublicationGrant,
    },
    ChangeStatus {
        change: ChangeAppStatus,
        start_timeout_ms: u64,
    },
    Delete {
        app_id: i32,
        expected_revision: String,
    },
    /// Persist and publish the subscription in the same accepted northward worker.
    #[serde(skip_serializing)]
    CreateSubscription(NewAppSub),
    /// Change the subscription without abandoning its accepted router update.
    #[serde(skip_serializing)]
    UpdateSubscription(AppSubUpdate),
    /// Deletion also survives the HTTP waiter's cancellation.
    #[serde(skip_serializing)]
    DeleteSubscription(i32),
}

struct TaskState {
    /// Fixed actual handles and their original-domain registry storage.
    tasks: TaskSet<()>,
    failure: Option<String>,
}

/// Installed storage dependencies of northward configuration publication.
pub(crate) struct AppConfigurationPersistence {
    /// Committed app edits and activation transitions in the installed storage.
    pub(crate) configuration: Arc<dyn AppConfigurationStore>,
    /// Owner of application and dependent-record removal.
    pub(crate) app_deletion: Arc<dyn AppDeletionStore>,
    /// Owner of atomic app queue policy edits and their durable receipts.
    pub(crate) app_queue: Arc<dyn AppQueueStore>,
    /// Owner of subscription writes and activation reads.
    pub(crate) subscriptions: Arc<dyn AppSubStore>,
}

/// One owner serializes app config commits and retains activation after HTTP loss.
pub(crate) struct AppConfigurationOwner {
    host_runtime: Handle,
    /// The existing manager's original process domain, never an equivalent quota.
    original: ByteBudget,
    configuration: Arc<dyn AppConfigurationStore>,
    app_deletion: Arc<dyn AppDeletionStore>,
    app_queue: Arc<dyn AppQueueStore>,
    /// Installed subscription mutations and activation reads.
    subscriptions: Arc<dyn AppSubStore>,
    manager: Arc<NGNorthwardManager>,
    events: Arc<NorthwardEventsBus>,
    shutdown_token: CancellationToken,
    commit: Mutex<()>,
    tasks: Mutex<TaskState>,
    capacity: Arc<AppConfigurationCapacity>,
    /// Original shared runtime atomics remain live across HTTP requests and patches.
    settings: Northward,
    stopping: Arc<AtomicBool>,
    admission_closed: AtomicBool,
}

impl AppConfigurationOwner {
    pub(crate) fn new(
        host_runtime: Handle,
        persistence: AppConfigurationPersistence,
        manager: Arc<NGNorthwardManager>,
        events: Arc<NorthwardEventsBus>,
        shutdown_token: CancellationToken,
        settings: Northward,
    ) -> NGResult<Arc<Self>> {
        let limits = settings.app_configuration;
        limits.validate()?;
        let original = manager.allocation_budget.clone();
        let tasks =
            TaskSet::new(&original, limits.max_pending).map_err(|_| NGError::ServiceUnavailable)?;
        Ok(Arc::new(Self {
            host_runtime,
            original,
            configuration: persistence.configuration,
            app_deletion: persistence.app_deletion,
            app_queue: persistence.app_queue,
            subscriptions: persistence.subscriptions,
            manager,
            events,
            shutdown_token,
            commit: Mutex::new(()),
            tasks: Mutex::new(TaskState {
                tasks,
                failure: None,
            }),
            capacity: Arc::new(AppConfigurationCapacity::new(limits)),
            settings,
            stopping: Arc::new(AtomicBool::new(false)),
            admission_closed: AtomicBool::new(false),
        }))
    }

    /// Observe the owner that actually admits app configuration work.
    pub(crate) fn quota_snapshot(&self) -> AppConfigurationQuotaSnapshot {
        self.capacity.snapshot(
            !self.admission_closed.load(Ordering::Acquire)
                && !self.shutdown_token.is_cancelled()
                && !self.stopping.load(Ordering::Acquire),
        )
    }

    /// Restore installed app revisions and subscriptions in the original startup order.
    pub(crate) async fn initialize_topology(
        &self,
        alarms: Arc<SqliteQuotaAlarms>,
        settings: &Settings,
        context: &StartupContext,
    ) -> NGResult<()> {
        context.check()?;
        self.manager
            .initialize_topology(
                &self.events,
                self.configuration.as_ref(),
                alarms,
                settings,
                context,
            )
            .await
    }

    /// Retain the replacement and both outcomes through actual commit and activation.
    pub(crate) async fn update(
        self: &Arc<Self>,
        update: RequestInput<UpdateApp>,
    ) -> RequestInput<NGResult<()>> {
        let start_timeout_ms = self.settings.start_timeout_ms();
        self.submit(update.map(|update| Operation::Update {
            update,
            start_timeout_ms,
        }))
        .await
    }

    /// Retain accepted creation after the HTTP waiter disconnects.
    pub(crate) async fn create(
        self: &Arc<Self>,
        create: RequestInput<NewApp>,
        initial_policy_authority: Option<QuotaPublicationGrant>,
    ) -> RequestInput<NGResult<()>> {
        let start_timeout_ms = self.settings.start_timeout_ms();
        self.submit(create.map(|create| Operation::Create {
            create,
            start_timeout_ms,
            initial_policy_authority,
        }))
        .await
    }

    /// Submit a versioned queue edit through the original application publication owner.
    pub(crate) async fn change_queue_quota(
        self: &Arc<Self>,
        app_id: i32,
        actor_id: i32,
        request: RequestInput<AppQueueQuotaChangeRequest>,
        grant: QuotaPublicationGrant,
    ) -> RequestInput<NGResult<()>> {
        let start_timeout_ms = self.settings.start_timeout_ms();
        self.submit(request.map(|request| Operation::ChangeQueueQuota {
            app_id,
            actor_id,
            request,
            start_timeout_ms,
            grant,
        }))
        .await
    }

    /// Preserve the same original arrival when publishing a status revision.
    pub(crate) async fn change_status(
        self: &Arc<Self>,
        change: RequestInput<ChangeAppStatus>,
    ) -> RequestInput<NGResult<()>> {
        let start_timeout_ms = self.settings.start_timeout_ms();
        self.submit(change.map(|change| Operation::ChangeStatus {
            change,
            start_timeout_ms,
        }))
        .await
    }

    /// The admitted query command shares the same durable deletion workflow.
    pub(crate) async fn delete(
        self: &Arc<Self>,
        request: RequestInput<(i32, String)>,
    ) -> RequestInput<NGResult<()>> {
        self.submit(
            request.map(|(app_id, expected_revision)| Operation::Delete {
                app_id,
                expected_revision,
            }),
        )
        .await
    }

    /// Subscription creation is accepted by the existing northward configuration owner.
    pub(crate) async fn create_subscription(
        self: &Arc<Self>,
        input: RequestInput<NewAppSub>,
    ) -> RequestInput<NGResult<()>> {
        self.submit(input.map(Operation::CreateSubscription)).await
    }

    /// Subscription updates keep actual database/router work owned after cancellation.
    pub(crate) async fn update_subscription(
        self: &Arc<Self>,
        input: RequestInput<AppSubUpdate>,
    ) -> RequestInput<NGResult<()>> {
        self.submit(input.map(Operation::UpdateSubscription)).await
    }

    /// Keep accepted subscription deletion and route retirement in the same real worker.
    pub(crate) async fn delete_subscription(
        self: &Arc<Self>,
        input: RequestInput<i32>,
    ) -> RequestInput<NGResult<()>> {
        self.submit(input.map(Operation::DeleteSubscription)).await
    }

    /// Recheck the admitted request's authority and deadline before publication.
    fn check(&self, input: &RequestInput<()>) -> NGResult<()> {
        if self.shutdown_token.is_cancelled()
            || self.stopping.load(Ordering::Acquire)
            || input.check().is_err()
        {
            return Err(NGError::ServiceUnavailable);
        }
        Ok(())
    }

    /// The actual task and its reply own the typed input independently of the HTTP waiter.
    async fn submit(
        self: &Arc<Self>,
        operation: RequestInput<Operation>,
    ) -> RequestInput<NGResult<()>> {
        let failed = operation.context();
        let prepare = (|| {
            self.check_admission()?;
            self.check(&failed)?;
            let origin = operation.origin();
            let admitted = match &*operation {
                // This fixed-size command retains its exact Web arrival. The
                // TaskSet separately admits the executing future on the app owner.
                Operation::ChangeQueueQuota { .. } => self
                    .manager
                    .quota_management
                    .get()
                    .is_some_and(|management| management.owns_request_origin(&**origin)),
                _ => origin.allocation_budget().is_same_domain(&self.original),
            };
            if !admitted {
                return Err(NGError::ServiceUnavailable);
            }
            // Subscription DTOs keep their original management-resource byte policy.
            // The app-specific replacement limit must not silently tighten that policy.
            if !matches!(
                &*operation,
                Operation::CreateSubscription(_)
                    | Operation::UpdateSubscription(_)
                    | Operation::DeleteSubscription(_)
            ) {
                let mut budget = PayloadCounter {
                    used: 0,
                    limit: self.capacity.limits.max_request_bytes,
                };
                serde_json::to_writer(&mut budget, &operation).map_err(|error| {
                    self.capacity.record_payload_refusal();
                    NGError::ResourceExhausted(format!(
                        "app configuration payload is invalid or too large: {error}"
                    ))
                })?;
            }
            AppConfigurationCapacity::admit(&self.capacity)
        })();
        let permit = match prepare {
            Ok(permit) => permit,
            Err(error) => return operation.map(|_| Err(error)),
        };
        let (reply, receive) = oneshot::channel();
        let mut tasks = self.tasks.lock().await;
        if let Err(error) = self.check_admission().and_then(|()| self.check(&failed)) {
            return operation.map(|_| Err(error));
        }
        while let Some(result) = tasks.tasks.try_join_next() {
            if let Err(error) = result {
                tasks
                    .failure
                    .get_or_insert_with(|| format!("app configuration owner task failed: {error}"));
            }
        }
        if let Some(reason) = tasks.failure.as_ref() {
            return operation.map(|_| Err(NGError::ShutdownError(reason.clone())));
        }
        let owner = Arc::clone(self);
        let context = operation.context();
        if tasks
            .tasks
            .try_spawn_on(&self.host_runtime, move || async move {
                let result = operation
                    .then(|operation| async move { owner.apply(operation, &context).await })
                    .await;
                drop(reply.send(result));
                drop(permit);
            })
            .is_err()
        {
            return failed.map(|()| Err(NGError::ServiceUnavailable));
        }
        drop(tasks);
        match receive.await {
            Ok(result) => result,
            Err(_) => failed.map(|()| {
                Err(NGError::ShutdownError(
                    "app configuration owner ended without a result".into(),
                ))
            }),
        }
    }

    async fn apply(&self, operation: Operation, context: &RequestInput<()>) -> NGResult<()> {
        let operation_guard = self.commit.lock().await;
        self.check(context)?;
        let result = match operation {
            Operation::Create {
                create,
                start_timeout_ms,
                initial_policy_authority,
            } => {
                self.create_locked(
                    create,
                    start_timeout_ms,
                    initial_policy_authority.as_ref(),
                    context,
                )
                .await
            }
            Operation::Update {
                update,
                start_timeout_ms,
            } => self.update_locked(update, start_timeout_ms, context).await,
            Operation::ChangeQueueQuota {
                app_id,
                actor_id,
                request,
                start_timeout_ms,
                grant,
            } => {
                self.change_queue_quota_locked(
                    app_id,
                    actor_id,
                    request,
                    start_timeout_ms,
                    grant,
                    context,
                )
                .await
            }
            Operation::ChangeStatus {
                change,
                start_timeout_ms,
            } => {
                self.change_status_locked(change, start_timeout_ms, context)
                    .await
            }
            Operation::Delete {
                app_id,
                expected_revision,
            } => {
                self.delete_locked(app_id, &expected_revision, context)
                    .await
            }
            Operation::CreateSubscription(input) => {
                self.check(context)?;
                let expected = self.subscriptions.owner(input.app_id).await?;
                let prepared = self.prepare_subscription(AppSubSelection {
                    app_id: input.app_id,
                    app_disabled: expected.disabled,
                    all_devices: input.all_devices,
                    device_ids: input.device_ids.as_deref(),
                    priority: input.priority,
                })?;
                self.check(context)?;
                self.commit_subscription(
                    SubscriptionChange::Create { input, expected },
                    prepared.as_deref(),
                    context,
                )
                .await?;
                if let Some(prepared) = prepared {
                    self.manager.update_subscription(prepared).await?;
                }
                Ok(())
            }
            Operation::UpdateSubscription(patch) => {
                self.check(context)?;
                let expected = self
                    .subscriptions
                    .preimage(patch.id, context.storage_credit())
                    .await?;
                if !patch.has_changes() {
                    return self.check(context);
                }
                let prepared = self.prepare_subscription(patch.resolve(expected.selection()))?;
                self.check(context)?;
                self.commit_subscription(
                    SubscriptionChange::Update { patch, expected },
                    prepared.as_deref(),
                    context,
                )
                .await?;
                if let Some(prepared) = prepared {
                    self.manager.update_subscription(prepared).await?;
                }
                Ok(())
            }
            Operation::DeleteSubscription(id) => {
                self.check(context)?;
                let app_id = self
                    .commit_subscription(SubscriptionChange::Delete { id }, None, context)
                    .await?;
                self.manager.remove_subscription(app_id);
                Ok(())
            }
        };
        drop(operation_guard);
        result
    }

    /// Serialise only the SQLite cutover and grant mask. Publishing an external
    /// subscription or waiting on plugin lifecycle must not own this shared guard.
    async fn commit_subscription(
        &self,
        change: SubscriptionChange,
        route: Option<&SubscriptionInfo>,
        context: &RequestInput<()>,
    ) -> NGResult<i32> {
        let index = &self.manager.southward_manager.runtime.index;
        let _cutover = index.publication.lock().await;
        self.check(context)?;
        let affected = match &change {
            SubscriptionChange::Create { input, .. } => Some(input.app_id),
            SubscriptionChange::Update { expected, .. } => Some(expected.app.id),
            SubscriptionChange::Delete { .. } => None,
        };
        let app = self
            .subscriptions
            .commit(
                change,
                context.storage_credit().clone(),
                context.origin().deadline(),
            )
            .await
            .inspect_err(|error| {
                // An unknown durable outcome cannot entitle an in-flight command.
                if error.unconfirmed_write().is_some() {
                    index.restrict_grants(affected, |_| false);
                }
            })?;
        if !route.is_some_and(|scope| scope.all_devices) {
            index.restrict_grants(Some(app), |device| {
                route.is_some_and(|scope| scope.permits(device))
            });
        }
        Ok(app)
    }

    /// Prepare a route for live publication. Activation reads the persisted selection for disabled apps.
    fn prepare_subscription(
        &self,
        selection: AppSubSelection<'_>,
    ) -> NGResult<Option<Shared<SubscriptionInfo>>> {
        if selection.app_disabled {
            return Ok(None);
        }
        Ok(Some(SubscriptionInfo::new(
            &self.original,
            selection.app_id,
            selection.all_devices,
            selection.device_ids,
            selection.priority,
        )?))
    }

    async fn create_locked(
        &self,
        create: NewApp,
        start_timeout_ms: u64,
        authority: Option<&QuotaPublicationGrant>,
        context: &RequestInput<()>,
    ) -> NGResult<()> {
        self.manager
            .validate_app_config_transition(
                create.plugin_id,
                None,
                &create.config,
                context.origin().deadline(),
            )
            .await?;
        self.check(context)?;
        let activation_grant = if create.queue_policy == QueuePolicy::default() {
            None
        } else {
            let grant = authority.ok_or(AuthError::Forbidden)?;
            grant.check()?;
            Some(grant)
        };
        let publication = self
            .manager
            .southward_manager
            .runtime
            .index
            .publication
            .lock()
            .await;
        self.check(context)?;
        let created = self.configuration.create(create).await?;
        drop(publication);
        self.activate(&created, start_timeout_ms, activation_grant)
            .await
    }

    async fn update_locked(
        &self,
        update: UpdateApp,
        start_timeout_ms: u64,
        context: &RequestInput<()>,
    ) -> NGResult<()> {
        let expected = parse_revision(&update.expected_revision)?;
        let previous = self
            .configuration
            .preimage(update.id)
            .await?
            .ok_or_else(|| NGError::ConfigurationError(format!("app {} is missing", update.id)))?;
        self.manager
            .validate_app_config_transition(
                previous.plugin_id,
                Some(&previous.config),
                &update.config,
                context.origin().deadline(),
            )
            .await?;
        self.check(context)?;
        let previous_revision = previous.revision?;
        if previous_revision != expected {
            return Err(NGError::ConfigurationConflict(
                "Northward app desired revision changed".into(),
            ));
        }
        if let Some(provided) = update.queue_policy {
            let current_queue = QueuePolicy::deserialize(&previous.queue_policy)
                .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
            if provided != current_queue {
                return Err(NGError::ConfigurationError(
                    "Use the versioned resource quota operation to change app queue settings"
                        .into(),
                ));
            }
        }
        let publication = self
            .manager
            .southward_manager
            .runtime
            .index
            .publication
            .lock()
            .await;
        self.check(context)?;
        let updated = self.configuration.update(update, expected).await?;
        drop(publication);
        self.activate(&updated, start_timeout_ms, None).await
    }

    async fn change_queue_quota_locked(
        &self,
        app_id: i32,
        actor_id: i32,
        request: AppQueueQuotaChangeRequest,
        start_timeout_ms: u64,
        grant: QuotaPublicationGrant,
        context: &RequestInput<()>,
    ) -> NGResult<()> {
        // This is serialized with every existing app edit and scope transition.
        self.check(context)?;
        grant.check()?;
        let publication = self
            .manager
            .southward_manager
            .runtime
            .index
            .publication
            .lock()
            .await;
        self.check(context)?;
        let Some(committed) = self
            .app_queue
            .commit(
                AppQueueScope { app_id, actor_id },
                request,
                AppQueueAuthority {
                    request: context.origin().clone(),
                    stopping: Arc::clone(&self.stopping),
                    grant: grant.clone(),
                },
            )
            .await?
        else {
            return Ok(());
        };
        drop(publication);
        let desired_revision = committed.receipt().desired_revision;
        let desired = committed.desired;
        let app = &committed.activation;

        // The accepted original worker finishes independently of the HTTP receiver.
        let activation = self.activate(app, start_timeout_ms, Some(&grant)).await;
        let (phase, owner) = match activation {
            Err(NGError::Authentication(_)) => (AppQueueQuotaPhase::AuthorityChanged, None),
            Err(_) => (AppQueueQuotaPhase::ApplyFailed, None),
            Ok(()) if app.status == Status::Disabled => (AppQueueQuotaPhase::SavedDisabled, None),
            Ok(()) => self
                .manager
                .get_app(app_id)
                .and_then(|active| active.queue_policy_witness(desired_revision, desired))
                .map_or((AppQueueQuotaPhase::VerificationPending, None), |witness| {
                    (AppQueueQuotaPhase::Applied, Some(witness.owner_id))
                }),
        };
        self.app_queue.settle(committed, phase, owner).await
    }

    async fn change_status_locked(
        &self,
        change: ChangeAppStatus,
        start_timeout_ms: u64,
        context: &RequestInput<()>,
    ) -> NGResult<()> {
        let expected = parse_revision(&change.expected_revision)?;
        let publication = self
            .manager
            .southward_manager
            .runtime
            .index
            .publication
            .lock()
            .await;
        self.check(context)?;
        let updated = self
            .configuration
            .change_status(change.id, change.status, expected)
            .await?;
        drop(publication);
        self.activate(&updated, start_timeout_ms, None).await
    }

    async fn delete_locked(
        &self,
        app_id: i32,
        expected_revision: &str,
        context: &RequestInput<()>,
    ) -> NGResult<()> {
        let expected = parse_revision(expected_revision)?;
        let publication = self
            .manager
            .southward_manager
            .runtime
            .index
            .publication
            .lock()
            .await;
        self.check(context)?;
        let revision = self
            .configuration
            .change_status(app_id, Status::Disabled, expected)
            .await?
            .revision;
        drop(publication);
        self.configuration
            .record_activation(app_id, revision, AppActivationUpdate::Activating)
            .await?;
        if let Err(error) = self.manager.stop_and_remove_app(app_id).await {
            self.configuration
                .record_activation(
                    app_id,
                    revision,
                    AppActivationUpdate::Failed(&bounded_error(&error.to_string())),
                )
                .await?;
            return Err(error);
        }
        self.configuration
            .record_activation(
                app_id,
                revision,
                AppActivationUpdate::Applied(Status::Disabled),
            )
            .await?;
        if let Err(error) = self.app_deletion.delete(app_id).await {
            let reason = bounded_error(&format!(
                "app stopped but database deletion failed: {error}"
            ));
            self.configuration
                .record_activation(app_id, revision, AppActivationUpdate::Failed(&reason))
                .await?;
            return Err(error);
        }
        Ok(())
    }

    async fn activate(
        &self,
        updated: &AppActivation,
        start_timeout_ms: u64,
        grant: Option<&QuotaPublicationGrant>,
    ) -> NGResult<()> {
        let revision = updated.revision;
        self.configuration
            .record_activation(updated.id, revision, AppActivationUpdate::Activating)
            .await?;

        let activation: NGResult<()> = async {
            match updated.status {
                Status::Disabled => {
                    if let Some(grant) = grant {
                        grant.check()?;
                    }
                    self.manager.stop_and_remove_app(updated.id).await
                }
                Status::Enabled => {
                    let subscriptions = self.subscriptions.find_by_app_id(updated.id).await?;
                    if let Some(grant) = grant {
                        grant.check()?;
                    }
                    self.manager
                        .restart_app(
                            updated,
                            subscriptions,
                            Arc::clone(&self.events),
                            CancellationToken::new(),
                            start_timeout_ms,
                        )
                        .await
                }
            }
        }
        .await;
        let outcome = match activation {
            Ok(()) => {
                self.configuration
                    .record_activation(
                        updated.id,
                        revision,
                        AppActivationUpdate::Applied(updated.status),
                    )
                    .await?;
                Ok(())
            }
            Err(error) => {
                let reason = bounded_error(&error.to_string());
                self.configuration
                    .record_activation(updated.id, revision, AppActivationUpdate::Failed(&reason))
                    .await?;
                Err(error)
            }
        };
        outcome
    }

    /// Fence admission without revoking the publication authority held by accepted work.
    pub(crate) fn close_admission(&self) {
        self.admission_closed.store(true, Ordering::Release);
    }

    fn check_admission(&self) -> NGResult<()> {
        if self.admission_closed.load(Ordering::Acquire) {
            return Err(NGError::ServiceUnavailable);
        }
        Ok(())
    }

    /// Stop admitting work, then join every already admitted update.
    /// Caller cancellation keeps every actual registered handle for a later retry.
    pub(crate) async fn shutdown(&self) -> NGResult<()> {
        self.close_admission();
        self.stopping.store(true, Ordering::Release);
        let mut tasks = self.tasks.lock().await;
        while let Some(result) = tasks.tasks.join_next().await {
            if let Err(error) = result {
                tasks
                    .failure
                    .get_or_insert_with(|| format!("app configuration owner task failed: {error}"));
            }
        }
        tasks
            .tasks
            .close()
            .map_err(|_| NGError::ServiceUnavailable)?;
        if let Some(reason) = tasks.failure.as_ref() {
            return Err(NGError::ShutdownError(reason.clone()));
        }
        Ok(())
    }
}

pub(super) fn bounded_error(error: &str) -> String {
    let mut end = error.len().min(4096);
    while !error.is_char_boundary(end) {
        end -= 1;
    }
    if end == 0 {
        "app activation failed without a diagnostic".into()
    } else {
        error[..end].to_owned()
    }
}

fn parse_revision(raw: &str) -> NGResult<u64> {
    if raw.is_empty()
        || raw.len() > 19
        || raw.starts_with('0')
        || !raw.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(NGError::ConfigurationError(
            "invalid expected app revision".into(),
        ));
    }
    raw.parse::<u64>()
        .ok()
        .filter(|revision| *revision <= i64::MAX as u64)
        .ok_or_else(|| NGError::ConfigurationError("invalid expected app revision".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        northward::loader::NorthwardRegistration,
        request_input_fixture,
        southward::{NGSouthwardManager, SubscriptionFilter},
    };
    use async_trait::async_trait;
    use dashmap::DashMap;
    use ng_gateway_common::metrics::{channel::bounded, NGMetricsHub};
    use ng_gateway_domain::{
        domain::{
            configuration::ConfigurationState, native_artifact::NorthwardProbeInfo,
            system_settings::PatchNorthwardSettingsRequest,
        },
        error::NGError,
        settings::{AppConfigurationSettings, ExtensionStoreSettings, Southward},
    };
    use ng_gateway_models::{
        artifact_platform::{BinaryArch, BinaryOsType},
        change::{NullablePatch, Patch},
    };
    use ng_gateway_runtime::{admission::ByteBudget as AdmissionByteBudget, allocation::Shared};
    use ng_gateway_sdk::{
        allocation::{PreparedShared, Shared as AllocationShared},
        delivery::{DeliveryRequest, DeliveryTicket},
        engineering,
        error::{NorthwardError, NorthwardResult},
        northward::{
            model::QueuePolicy, NorthwardInitContext, Plugin, PluginConfig, PluginFactory,
        },
        retry::RetryPolicy,
        revocation,
        supervision::{
            observer::NorthwardObserverLabels,
            state::{ConnectionState, Phase},
        },
    };
    use ng_gateway_test_support::sqlite::InstalledSqlite;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
    use serde_json::Value;
    use std::{
        error::Error as StdError, io::ErrorKind as StdErrorKind, sync::atomic::AtomicBool,
        time::Duration,
    };
    use tokio::{
        runtime::Handle,
        sync::{watch, Semaphore},
        time::{self, Instant},
    };
    use watch::{Receiver, Sender};

    #[derive(Debug)]
    struct TestConfig;
    impl PluginConfig for TestConfig {}

    struct DelayedPlugin {
        state: Sender<Arc<ConnectionState>>,
    }

    #[async_trait]
    impl Plugin for DelayedPlugin {
        async fn start(&self) -> NorthwardResult<()> {
            Ok(())
        }
        async fn stop(&self) -> NorthwardResult<()> {
            Ok(())
        }
        fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>> {
            self.state.subscribe()
        }
        async fn submit_delivery(
            &self,
            request: DeliveryRequest,
        ) -> NorthwardResult<DeliveryTicket> {
            Err(NorthwardError::CapabilityNotSupported {
                capability_id: format!("delivery:{}", request.delivery_id),
            })
        }
    }

    struct Factory {
        started: Arc<Semaphore>,
        release: Arc<Semaphore>,
        fail_next_create: Arc<AtomicBool>,
        /// The connection-wait test leaves a created plugin observably unconnected.
        connect_new: Arc<AtomicBool>,
    }

    #[async_trait]
    impl PluginFactory for Factory {
        async fn create_plugin(
            &self,
            context: NorthwardInitContext,
        ) -> NorthwardResult<AllocationShared<dyn Plugin>> {
            let output_storage =
                PreparedShared::try_new(&context.allocation_budget).map_err(|error| {
                    NorthwardError::RuntimeError {
                        reason: format!("fixture plugin output admission refused: {error}"),
                    }
                })?;

            if context.app_id <= 0 {
                return Err(NorthwardError::ConfigurationError {
                    message: "test app id must be positive".into(),
                });
            }
            if self.fail_next_create.swap(false, Ordering::AcqRel) {
                return Err(NorthwardError::ConfigurationError {
                    message: "test plugin rejected candidate configuration".into(),
                });
            }
            self.started.add_permits(1);
            self.release
                .acquire()
                .await
                .map_err(|error| NorthwardError::RuntimeError {
                    reason: error.to_string(),
                })?
                .forget();
            let phase = if self.connect_new.load(Ordering::Acquire) {
                Phase::Connected
            } else {
                Phase::Connecting
            };
            let initial = ConnectionState::arc_now(phase, 1);
            context
                .observer_factory
                .create_northward(NorthwardObserverLabels {
                    app_id: context.app_id,
                    plugin_kind: Arc::from("configuration-fixture"),
                })
                .on_state(&initial);
            let (state, _) = watch::channel(initial);
            Ok(output_storage
                .initialize(DelayedPlugin { state })
                .map_err(|error| NorthwardError::RuntimeError {
                    reason: format!("plugin output initialization failed: {error}"),
                })?
                .map(|value| value as &dyn Plugin))
        }
        fn convert_plugin_config(&self, config: Value) -> NorthwardResult<Arc<dyn PluginConfig>> {
            if !config.is_object() {
                return Err(NorthwardError::ConfigurationError {
                    message: "test plugin config must be an object".into(),
                });
            }
            Ok(Arc::new(TestConfig))
        }
        fn validate_config_transition(
            &self,
            previous: &dyn PluginConfig,
            candidate: &dyn PluginConfig,
        ) -> NorthwardResult<()> {
            if previous.downcast_ref::<TestConfig>().is_none()
                || candidate.downcast_ref::<TestConfig>().is_none()
            {
                return Err(NorthwardError::ConfigurationError {
                    message: "test plugin config type changed".into(),
                });
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancelled_http_waiter_does_not_detach_app_activation() -> Result<(), Box<dyn StdError>>
    {
        let installed = InstalledSqlite::new().await?;
        let (storage, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
        let apps = storage.app_configuration_store();
        let states = storage.app_queue_reader();
        let subscriptions = storage.app_subscriptions();
        let persistence = || AppConfigurationPersistence {
            configuration: Arc::clone(&apps),
            app_deletion: storage.app_deletion(),
            app_queue: storage.app_queue_store(),
            subscriptions: Arc::clone(&subscriptions),
        };
        let metrics = Arc::new(NGMetricsHub::new()?);
        let southward = Arc::new(NGSouthwardManager::new(
            Arc::new(DashMap::new()),
            Arc::clone(&metrics),
            Arc::new(Southward::default()),
            Arc::new(revocation::Unavailable),
            Arc::new(engineering::Unavailable),
            {
                let root = AdmissionByteBudget::control_bytes().expect("test root layout");
                AdmissionByteBudget::try_new(
                    root.checked_add(256 * 1024 * 1024)
                        .expect("test quota total"),
                )
                .expect("test budget admission")
            }
            .into(),
            Handle::current(),
        )?);
        let started = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let fail_next_create = Arc::new(AtomicBool::new(false));
        let connect_new = Arc::new(AtomicBool::new(true));
        let plugins = Arc::new(DashMap::new());
        let factory: Shared<dyn PluginFactory> =
            Shared::try_new(&southward.allocation_budget, || Factory {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
                fail_next_create: Arc::clone(&fail_next_create),
                connect_new: Arc::clone(&connect_new),
            })
            .map_err(|error| NGError::Error(format!("fixture factory admission refused: {error}")))?
            .map(|value| value as &dyn PluginFactory);
        plugins.insert(
            3,
            NorthwardRegistration::fixture(
                factory,
                NorthwardProbeInfo {
                    plugin_type: "configuration-test".into(),
                    name: "configuration-test".into(),
                    description: None,
                    version: "1.0.0".into(),
                    boot_contract: "boot".into(),
                    sdk_version: "fixture".into(),
                    build_id: "fixture".into(),
                    metadata: Vec::new(),
                    size: 1,
                    checksum: "a".repeat(64),
                    os_type: BinaryOsType::current(),
                    os_arch: BinaryArch::current(),
                },
            ),
        );
        let manager = NGNorthwardManager::new(
            plugins,
            Arc::clone(&metrics),
            southward,
            storage.app_extensions(),
            Handle::current(),
            ExtensionStoreSettings::default(),
        )?;
        let (sender, event_receiver) = bounded(&metrics, "app-config-test-events", 4)?;
        let events = Arc::new(NorthwardEventsBus::new(sender, &Northward::default())?);
        let startup: Northward = serde_json::from_value(serde_json::json!({
            "app_configuration": {"max_pending": 1}
        }))?;
        let owner = AppConfigurationOwner::new(
            Handle::current(),
            persistence(),
            Arc::clone(&manager),
            events,
            CancellationToken::new(),
            startup,
        )?;
        let create = NewApp {
            plugin_id: 3,
            name: "test".into(),
            description: None,
            config: serde_json::json!({}),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        };
        let waiter_owner = Arc::clone(&owner);
        let input = request_input_fixture::input(&owner.original, || create)?;
        let mut waiter =
            tokio::spawn(async move { waiter_owner.create(input, None).await.into_parts().value });
        match time::timeout(Duration::from_secs(3), started.acquire()).await {
            Ok(Ok(permit)) => permit.forget(),
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => {
                let result = time::timeout(Duration::from_secs(1), &mut waiter).await??;
                return Err(format!("app did not enter native start: {result:?}").into());
            }
        }
        let sample = owner.quota_snapshot();
        assert_eq!(sample.pending.limit.0, 1);
        assert_eq!(sample.pending.used.0, 1);
        assert_eq!(sample.pending.peak.0, 1);
        let blocked = request_input_fixture::input(&owner.original, || NewApp {
            plugin_id: 3,
            name: "over the publication count".into(),
            description: None,
            config: serde_json::json!({}),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })?;
        assert!(matches!(
            owner.create(blocked, None).await.into_parts().value,
            Err(NGError::AppConfigurationBusy)
        ));
        assert_eq!(owner.quota_snapshot().refused_pending.0, 1);
        waiter.abort();
        assert!(matches!(waiter.await, Err(error) if error.is_cancelled()));
        assert_eq!(owner.quota_snapshot().pending.used.0, 1);
        assert!(time::timeout(Duration::from_millis(20), owner.shutdown())
            .await
            .is_err());
        release.add_permits(1);
        time::timeout(Duration::from_secs(3), owner.shutdown()).await??;
        assert_eq!(owner.quota_snapshot().pending.used.0, 0);
        assert!(!owner.quota_snapshot().accepting);
        let app = apps
            .next_startup_app(None)
            .await?
            .ok_or("app missing after owned activation")?
            .activation?;
        let active = states
            .source(app.id)
            .await?
            .ok_or("missing activation state")?;
        assert_eq!(active.state, ConfigurationState::Active);
        assert_eq!(active.applied_revision.map(|value| value.0), Some(1));
        // The same real owner publishes subscription create/update/delete and keeps
        // the management resource independent of the app replacement byte limit.
        let subscription_owner = AppConfigurationOwner::new(
            Handle::current(),
            persistence(),
            Arc::clone(&manager),
            Arc::clone(&owner.events),
            CancellationToken::new(),
            {
                let mut settings = Northward::default();
                settings.app_configuration = AppConfigurationSettings {
                    max_pending: 2,
                    max_request_bytes: 1024,
                };
                settings
            },
        )?;
        let input = request_input_fixture::input(&subscription_owner.original, || NewAppSub {
            app_id: app.id,
            all_devices: true,
            device_ids: None,
            priority: 10,
        })?;
        let foreign = ByteBudget::try_new(subscription_owner.original.limit())?;
        let foreign_ids = Shared::try_from_slice(&foreign, &[3])?;
        assert!(manager
            .southward_manager
            .list_connected_devices(SubscriptionFilter::DeviceIds(foreign_ids))
            .is_err());
        let native_ids = Shared::try_from_slice(&subscription_owner.original, &[3, 3])?;
        let occupied = subscription_owner
            .original
            .reserve(subscription_owner.original.limit() - subscription_owner.original.used_bytes())
            .ok_or("fixture counter reservation failed")?;
        let native = manager
            .southward_manager
            .list_connected_devices(SubscriptionFilter::DeviceIds(native_ids.clone()));
        println!(
            "CONNECTED_SNAPSHOT_FULL_DOMAIN accepted={} used={}",
            native.is_ok(),
            subscription_owner.original.used_bytes()
        );
        assert!(
            matches!(native, Err(NGError::IoError(ref error)) if error.kind() == StdErrorKind::OutOfMemory)
        );
        let routing: NGResult<()> =
            match SubscriptionInfo::new(&subscription_owner.original, app.id, true, None, 10) {
                Ok(prepared) => manager.update_subscription(prepared).await,
                Err(error) => Err(error.into()),
            };
        let published = manager.router.has_subscriptions(app.id);
        println!(
            "PERSISTENT_ROUTER_FULL_ORIGINAL limit={} used={} result={routing:?} live_route={published}",
            subscription_owner.original.limit(),
            subscription_owner.original.used_bytes()
        );
        assert!(
            routing.is_err(),
            "full original domain accepted persistent subscription"
        );
        assert!(
            !published,
            "full original domain published a live routing grant"
        );
        // Capacity can disappear after task admission but before its real commit stage.
        let result = subscription_owner
            .apply(
                Operation::CreateSubscription(NewAppSub {
                    app_id: app.id,
                    all_devices: true,
                    device_ids: None,
                    priority: 10,
                }),
                &input.context(),
            )
            .await;
        assert!(
            result.is_err(),
            "full receiving storage reached database commit"
        );
        assert!(subscription_owner
            .create_subscription(input)
            .await
            .into_parts()
            .value
            .is_err());
        drop(occupied);
        let recovered = manager
            .southward_manager
            .list_connected_devices(SubscriptionFilter::DeviceIds(native_ids))?;
        assert!(recovered.is_empty());
        drop(recovered);
        assert!(subscriptions.find_by_app_id(app.id).await?.is_none());
        let input = request_input_fixture::input(&subscription_owner.original, || NewAppSub {
            app_id: app.id,
            all_devices: true,
            device_ids: None,
            priority: 10,
        })?;
        subscription_owner
            .create_subscription(input)
            .await
            .into_parts()
            .value?;
        let stored = subscriptions
            .find_by_app_id(app.id)
            .await?
            .ok_or("missing accepted subscription")?;
        assert!(stored.all_devices);
        assert!(manager.router.has_subscriptions(app.id));
        // Prepare before persistence; omitted IDs must retain the same transaction snapshot.
        let input = request_input_fixture::input(&subscription_owner.original, || AppSubUpdate {
            id: stored.id,
            all_devices: Patch::Set(false),
            device_ids: NullablePatch::Set(vec![9, 3, 9]),
            priority: Patch::Set(12),
        })?;
        subscription_owner
            .update_subscription(input)
            .await
            .into_parts()
            .value?;
        let input = request_input_fixture::input(&subscription_owner.original, || AppSubUpdate {
            id: stored.id,
            all_devices: Patch::Keep,
            device_ids: NullablePatch::Keep,
            priority: Patch::Set(13),
        })?;
        subscription_owner
            .update_subscription(input)
            .await
            .into_parts()
            .value?;
        let saved = subscriptions
            .find_by_app_id(app.id)
            .await?
            .ok_or("missing retained IDs")?;
        assert!(!saved.all_devices);
        assert_eq!(saved.priority, 13);
        assert_eq!(saved.device_ids.as_deref(), Some(&[9, 3, 9][..]));
        let row = apps
            .next_startup_app(Some(app.id - 1))
            .await?
            .ok_or("application absent from persisted topology")?;
        let subscription = row.subscription?.ok_or("topology omitted subscription")?;
        assert_eq!(subscription.id, saved.id);
        assert_eq!(subscription.device_ids.as_deref(), Some(&[9, 3, 9][..]));
        assert_eq!(subscription.priority, 13);
        assert_eq!(
            manager
                .router
                .get_subscription_info(app.id)
                .map(|info| info.device_ids().to_vec()),
            Some(vec![3, 9])
        );
        let context = request_input_fixture::input(&subscription_owner.original, || ())?;
        let occupied = subscription_owner
            .original
            .reserve(subscription_owner.original.limit() - subscription_owner.original.used_bytes())
            .ok_or("update stage reservation failed")?;
        let result = subscription_owner
            .apply(
                Operation::UpdateSubscription(AppSubUpdate {
                    id: stored.id,
                    all_devices: Patch::Keep,
                    device_ids: NullablePatch::Clear,
                    priority: Patch::Set(14),
                }),
                &context,
            )
            .await;
        assert!(
            result.is_err(),
            "unadmitted receiving data reached update commit"
        );
        drop(occupied);
        drop(context);
        let saved = subscriptions
            .find_by_app_id(app.id)
            .await?
            .ok_or("lost refused update")?;
        assert_eq!(saved.priority, 13);
        assert_eq!(saved.device_ids.as_deref(), Some(&[9, 3, 9][..]));
        assert!(manager.router.permits(app.id, 3));

        let input = request_input_fixture::input(&subscription_owner.original, || AppSubUpdate {
            id: stored.id,
            all_devices: Patch::Keep,
            device_ids: NullablePatch::Set(Vec::new()),
            priority: Patch::Keep,
        })?;
        subscription_owner
            .update_subscription(input)
            .await
            .into_parts()
            .value?;
        let empty = subscriptions
            .find_by_app_id(app.id)
            .await?
            .ok_or("missing subscription with explicit empty IDs")?;
        assert_eq!(empty.device_ids.as_deref(), Some(&[][..]));
        assert_eq!(empty.priority, 13);

        let input = request_input_fixture::input(&subscription_owner.original, || AppSubUpdate {
            id: stored.id,
            all_devices: Patch::Keep,
            device_ids: NullablePatch::Clear,
            priority: Patch::Set(11),
        })?;
        subscription_owner
            .update_subscription(input)
            .await
            .into_parts()
            .value?;
        let stored = subscriptions
            .find_by_app_id(app.id)
            .await?
            .ok_or("missing updated subscription")?;
        assert!(!stored.all_devices);
        assert!(stored.device_ids.is_none());
        assert_eq!(stored.priority, 11);
        assert!(!manager.router.has_subscriptions(app.id));
        let input = request_input_fixture::input(&subscription_owner.original, || stored.id)?;
        subscription_owner
            .delete_subscription(input)
            .await
            .into_parts()
            .value?;
        assert!(subscriptions.find_by_app_id(app.id).await?.is_none());
        subscription_owner.shutdown().await?;
        let update_owner = AppConfigurationOwner::new(
            Handle::current(),
            persistence(),
            Arc::clone(&manager),
            Arc::clone(&owner.events),
            CancellationToken::new(),
            Northward::default(),
        )?;
        fail_next_create.store(true, Ordering::Release);
        let input = request_input_fixture::input(&update_owner.original, || UpdateApp {
            id: app.id,
            name: "test updated".into(),
            description: None,
            config: serde_json::json!({"revision": 2}),
            retry_policy: RetryPolicy::default(),
            queue_policy: None,
            expected_revision: "1".into(),
        })?;
        assert!(update_owner.update(input).await.into_parts().value.is_err());
        let failed_update = states
            .source(app.id)
            .await?
            .ok_or("app disappeared after failed activation")?;
        assert_eq!(failed_update.state, ConfigurationState::Failed);
        assert_eq!(failed_update.desired_revision.0, 2);
        assert_eq!(failed_update.applied_revision.map(|value| value.0), Some(1));
        update_owner.shutdown().await?;
        let delete_owner = AppConfigurationOwner::new(
            Handle::current(),
            persistence(),
            Arc::clone(&manager),
            Arc::clone(&owner.events),
            CancellationToken::new(),
            Northward::default(),
        )?;
        db.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO app_ext(app_id,key,value) VALUES(?,?,?)",
            [app.id.into(), "fixture".into(), "{}".into()],
        ))
        .await?;
        db.execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "CREATE TRIGGER fail_app_ext_delete BEFORE DELETE ON app_ext BEGIN SELECT RAISE(ABORT,'fixture extension cleanup failure'); END",
        ))
        .await?;
        let input = request_input_fixture::input(&delete_owner.original, || (app.id, "2".into()))?;
        assert!(matches!(
            delete_owner.delete(input).await.into_parts().value,
            Err(NGError::StorageError(error))
                if error.to_string().contains("fixture extension cleanup failure")
        ));
        let failed = states
            .source(app.id)
            .await?
            .ok_or("app disappeared after failed deletion")?;
        assert_eq!(failed.state, ConfigurationState::Failed);
        assert_eq!(failed.applied_revision.map(|value| value.0), Some(3));
        assert!(!failed.enabled);
        db.execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "DROP TRIGGER fail_app_ext_delete",
        ))
        .await?;
        let input = request_input_fixture::input(&delete_owner.original, || (app.id, "3".into()))?;
        delete_owner.delete(input).await.into_parts().value?;
        assert!(states.source(app.id).await?.is_none());
        delete_owner.shutdown().await?;
        // Construction completes; the actual connection-state wait must use the live patch.
        connect_new.store(false, Ordering::Release);
        release.add_permits(1);
        let source_settings = Northward::default();
        let live_owner = AppConfigurationOwner::new(
            Handle::current(),
            persistence(),
            Arc::clone(&manager),
            Arc::clone(&owner.events),
            CancellationToken::new(),
            source_settings.clone(),
        )?;
        source_settings.apply_runtime_patch(&PatchNorthwardSettingsRequest {
            start_timeout_ms: Some(30),
        });
        let input = request_input_fixture::input(&live_owner.original, || NewApp {
            plugin_id: 3,
            name: "live-setting-timeout".into(),
            description: None,
            config: serde_json::json!({}),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })?;
        let outcome = time::timeout(Duration::from_secs(1), live_owner.create(input, None)).await?;
        assert!(outcome.into_parts().value.is_err());
        let timed_out = apps
            .next_startup_app(None)
            .await?
            .ok_or("missing timed-out desired app")?
            .activation?;
        let stored = states
            .source(timed_out.id)
            .await?
            .ok_or("missing timeout state")?;
        assert_eq!(stored.state, ConfigurationState::Failed);
        assert_eq!(stored.desired_revision.0, 1);
        live_owner.shutdown().await?;
        manager
            .shutdown(Instant::now() + Duration::from_secs(2))
            .await?;
        drop(event_receiver);
        drop(states);
        drop(apps);
        storage.close().await?;
        Ok(())
    }
}
