//! Host-owned northward app configuration publication and activation.

use super::{bus::NorthwardEventsBus, manager::NGNorthwardManager};
use crate::configuration::PayloadCounter;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{
    domain::{
        configuration::ConfigurationState,
        prelude::{ChangeAppStatus, NewApp, UpdateApp},
    },
    enums::common::Status,
    settings::AppConfigurationSettings,
};
use ng_gateway_repository::{
    app_configuration::{AppConfigurationError, AppConfigurationRepository},
    app_sub::AppSubRepository,
    AppRepository,
};
use sea_orm::{DatabaseConnection, EntityTrait, IntoActiveModel};
use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::{
    sync::{oneshot, Mutex, Semaphore},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

#[derive(Serialize)]
enum Operation {
    Create {
        create: NewApp,
        start_timeout_ms: u64,
    },
    Update {
        update: UpdateApp,
        start_timeout_ms: u64,
    },
    ChangeStatus {
        change: ChangeAppStatus,
        start_timeout_ms: u64,
    },
    Delete {
        app_id: i32,
        expected_revision: String,
    },
}

#[derive(Default)]
struct TaskState {
    tasks: JoinSet<()>,
    failure: Option<String>,
}

/// One owner serializes app config commits and retains activation after HTTP loss.
pub(crate) struct AppConfigurationOwner {
    host_runtime: tokio::runtime::Handle,
    db: DatabaseConnection,
    manager: Arc<NGNorthwardManager>,
    events: Arc<NorthwardEventsBus>,
    shutdown_token: CancellationToken,
    commit: Mutex<()>,
    tasks: Mutex<TaskState>,
    permits: Arc<Semaphore>,
    max_request_bytes: usize,
    stopping: AtomicBool,
}

impl AppConfigurationOwner {
    pub(crate) fn new(
        host_runtime: tokio::runtime::Handle,
        db: DatabaseConnection,
        manager: Arc<NGNorthwardManager>,
        events: Arc<NorthwardEventsBus>,
        shutdown_token: CancellationToken,
        limits: AppConfigurationSettings,
    ) -> NGResult<Arc<Self>> {
        limits.validate()?;
        Ok(Arc::new(Self {
            host_runtime,
            db,
            manager,
            events,
            shutdown_token,
            commit: Mutex::new(()),
            tasks: Mutex::new(TaskState::default()),
            permits: Arc::new(Semaphore::new(limits.max_pending)),
            max_request_bytes: limits.max_request_bytes,
            stopping: AtomicBool::new(false),
        }))
    }

    pub(crate) async fn update(
        self: &Arc<Self>,
        update: UpdateApp,
        start_timeout_ms: u64,
    ) -> NGResult<()> {
        self.submit(Operation::Update {
            update,
            start_timeout_ms,
        })
        .await
    }

    pub(crate) async fn create(
        self: &Arc<Self>,
        create: NewApp,
        start_timeout_ms: u64,
    ) -> NGResult<()> {
        self.submit(Operation::Create {
            create,
            start_timeout_ms,
        })
        .await
    }

    pub(crate) async fn change_status(
        self: &Arc<Self>,
        change: ChangeAppStatus,
        start_timeout_ms: u64,
    ) -> NGResult<()> {
        self.submit(Operation::ChangeStatus {
            change,
            start_timeout_ms,
        })
        .await
    }

    pub(crate) async fn delete(
        self: &Arc<Self>,
        app_id: i32,
        expected_revision: String,
    ) -> NGResult<()> {
        self.submit(Operation::Delete {
            app_id,
            expected_revision,
        })
        .await
    }

    async fn submit(self: &Arc<Self>, operation: Operation) -> NGResult<()> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(NGError::ServiceUnavailable);
        }
        let mut budget = PayloadCounter {
            used: 0,
            limit: self.max_request_bytes,
        };
        serde_json::to_writer(&mut budget, &operation).map_err(|error| {
            NGError::ResourceExhausted(format!(
                "app configuration payload is invalid or too large: {error}"
            ))
        })?;
        let permit = Arc::clone(&self.permits)
            .try_acquire_owned()
            .map_err(|_| NGError::ResourceExhausted("app configuration updates are full".into()))?;
        let (reply, receive) = oneshot::channel();
        let owner = Arc::clone(self);
        let mut tasks = self.tasks.lock().await;
        if self.stopping.load(Ordering::Acquire) {
            return Err(NGError::ServiceUnavailable);
        }
        while let Some(result) = tasks.tasks.try_join_next() {
            if let Err(error) = result {
                tasks
                    .failure
                    .get_or_insert_with(|| format!("app configuration owner task failed: {error}"));
            }
        }
        if let Some(reason) = tasks.failure.as_ref() {
            return Err(NGError::ShutdownError(reason.clone()));
        }
        tasks.tasks.spawn_on(
            async move {
                let result = owner.apply(operation).await;
                drop(reply.send(result));
                drop(permit);
            },
            &self.host_runtime,
        );
        drop(tasks);
        receive.await.map_err(|_| {
            NGError::ShutdownError("app configuration owner ended without a result".into())
        })?
    }

    async fn apply(&self, operation: Operation) -> NGResult<()> {
        let operation_guard = self.commit.lock().await;
        let result = match operation {
            Operation::Create {
                create,
                start_timeout_ms,
            } => self.create_locked(create, start_timeout_ms).await,
            Operation::Update {
                update,
                start_timeout_ms,
            } => self.update_locked(update, start_timeout_ms).await,
            Operation::ChangeStatus {
                change,
                start_timeout_ms,
            } => self.change_status_locked(change, start_timeout_ms).await,
            Operation::Delete {
                app_id,
                expected_revision,
            } => self.delete_locked(app_id, &expected_revision).await,
        };
        drop(operation_guard);
        result
    }

    async fn create_locked(&self, create: NewApp, start_timeout_ms: u64) -> NGResult<()> {
        self.manager
            .validate_app_config_transition(create.plugin_id, None, &create.config)?;
        let created = AppRepository::create(&self.db, create.into_active_model()).await?;
        self.activate(&created, start_timeout_ms).await
    }

    async fn update_locked(&self, update: UpdateApp, start_timeout_ms: u64) -> NGResult<()> {
        let expected = parse_revision(&update.expected_revision)?;
        let previous = ng_gateway_models::entities::app::Entity::find_by_id(update.id)
            .one(&self.db)
            .await?
            .ok_or_else(|| NGError::ConfigurationError(format!("app {} is missing", update.id)))?;
        self.manager.validate_app_config_transition(
            previous.plugin_id,
            Some(&previous.config),
            &update.config,
        )?;
        let updated =
            AppConfigurationRepository::advance(&self.db, update.into_active_model(), expected)
                .await
                .map_err(configuration_error)?;
        self.activate(&updated, start_timeout_ms).await
    }

    async fn change_status_locked(
        &self,
        change: ChangeAppStatus,
        start_timeout_ms: u64,
    ) -> NGResult<()> {
        let expected = parse_revision(&change.expected_revision)?;
        let updated =
            AppConfigurationRepository::advance(&self.db, change.into_active_model(), expected)
                .await
                .map_err(configuration_error)?;
        self.activate(&updated, start_timeout_ms).await
    }

    async fn delete_locked(&self, app_id: i32, expected_revision: &str) -> NGResult<()> {
        let expected = parse_revision(expected_revision)?;
        let updated = AppConfigurationRepository::advance(
            &self.db,
            ng_gateway_models::entities::app::ActiveModel {
                id: sea_orm::ActiveValue::Set(app_id),
                status: sea_orm::ActiveValue::Set(Status::Disabled),
                ..Default::default()
            },
            expected,
        )
        .await
        .map_err(configuration_error)?;
        let revision = updated
            .validate_configuration()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        AppConfigurationRepository::mark_activating(&self.db, app_id, revision)
            .await
            .map_err(configuration_error)?;
        if let Err(error) = self.manager.stop_and_remove_app(app_id).await {
            AppConfigurationRepository::mark_failed(
                &self.db,
                app_id,
                revision,
                &bounded_error(&error.to_string()),
            )
            .await
            .map_err(configuration_error)?;
            return Err(error);
        }
        AppConfigurationRepository::mark_applied(
            &self.db,
            app_id,
            revision,
            ConfigurationState::Disabled,
        )
        .await
        .map_err(configuration_error)?;
        if let Err(error) = AppRepository::delete_deep(&self.db, app_id).await {
            let reason = bounded_error(&format!(
                "app stopped but database deletion failed: {error}"
            ));
            AppConfigurationRepository::mark_failed(&self.db, app_id, revision, &reason)
                .await
                .map_err(configuration_error)?;
            return Err(NGError::StorageError(error));
        }
        Ok(())
    }

    async fn activate(
        &self,
        updated: &ng_gateway_models::entities::prelude::AppModel,
        start_timeout_ms: u64,
    ) -> NGResult<()> {
        let revision = updated
            .validate_configuration()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        AppConfigurationRepository::mark_activating(&self.db, updated.id, revision)
            .await
            .map_err(configuration_error)?;

        let activation: NGResult<()> = async {
            match updated.status {
                Status::Disabled => self.manager.stop_and_remove_app(updated.id).await,
                Status::Enabled => {
                    let subscriptions =
                        AppSubRepository::find_by_app_id(&self.db, updated.id).await?;
                    self.manager
                        .restart_app(
                            updated,
                            subscriptions,
                            Arc::clone(&self.events),
                            self.shutdown_token.child_token(),
                            start_timeout_ms,
                        )
                        .await
                }
            }
        }
        .await;
        let outcome = match activation {
            Ok(()) => {
                let state = if updated.status == Status::Enabled {
                    ConfigurationState::Active
                } else {
                    ConfigurationState::Disabled
                };
                AppConfigurationRepository::mark_applied(&self.db, updated.id, revision, state)
                    .await
                    .map_err(configuration_error)?;
                Ok(())
            }
            Err(error) => {
                let reason = bounded_error(&error.to_string());
                AppConfigurationRepository::mark_failed(&self.db, updated.id, revision, &reason)
                    .await
                    .map_err(configuration_error)?;
                Err(error)
            }
        };
        outcome
    }

    /// Stop admitting work, then join every already admitted update.
    /// Caller cancellation keeps the same JoinSet for a later retry.
    pub(crate) async fn shutdown(&self) -> NGResult<()> {
        self.stopping.store(true, Ordering::Release);
        let mut tasks = self.tasks.lock().await;
        while let Some(result) = tasks.tasks.join_next().await {
            if let Err(error) = result {
                tasks
                    .failure
                    .get_or_insert_with(|| format!("app configuration owner task failed: {error}"));
            }
        }
        if let Some(reason) = tasks.failure.as_ref() {
            return Err(NGError::ShutdownError(reason.clone()));
        }
        Ok(())
    }
}

fn configuration_error(error: AppConfigurationError) -> NGError {
    match error {
        AppConfigurationError::Conflict { .. } => NGError::ConfigurationConflict(error.to_string()),
        _ => NGError::ConfigurationError(error.to_string()),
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
    use crate::{northward::loader::NorthwardRegistration, southward::NGSouthwardManager};
    use async_trait::async_trait;
    use dashmap::DashMap;
    use ng_gateway_common::metrics::{channel::bounded, NGMetricsHub};
    use ng_gateway_models::settings::{ExtensionStoreSettings, Northward, Southward};
    use ng_gateway_sdk::{
        bin_inspect::{BinaryArch, BinaryOsType},
        delivery::{DeliveryRequest, DeliveryTicket},
        error::NorthwardResult,
        northward::{
            model::QueuePolicy, probe::NorthwardProbeInfo, NorthwardInitContext, Plugin,
            PluginConfig, PluginFactory,
        },
        retry::RetryPolicy,
        supervision::state::{ConnectionState, Phase},
    };
    use sea_orm::{
        ConnectOptions, ConnectionTrait, Database, DatabaseBackend, EntityTrait, Statement,
    };
    use std::{sync::atomic::AtomicBool, time::Duration};
    use tokio::sync::{watch, Semaphore};

    #[derive(Debug)]
    struct TestConfig;
    impl PluginConfig for TestConfig {}

    struct DelayedPlugin {
        state: watch::Sender<Arc<ConnectionState>>,
    }

    #[async_trait]
    impl Plugin for DelayedPlugin {
        async fn start(&self) -> NorthwardResult<()> {
            Ok(())
        }
        async fn stop(&self) -> NorthwardResult<()> {
            Ok(())
        }
        fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
            self.state.subscribe()
        }
        async fn submit_delivery(
            &self,
            request: DeliveryRequest,
        ) -> NorthwardResult<DeliveryTicket> {
            Err(
                ng_gateway_sdk::error::NorthwardError::CapabilityNotSupported {
                    capability_id: format!("delivery:{}", request.delivery_id),
                },
            )
        }
    }

    struct Factory {
        started: Arc<Semaphore>,
        release: Arc<Semaphore>,
        fail_next_create: Arc<AtomicBool>,
    }

    #[async_trait]
    impl PluginFactory for Factory {
        async fn create_plugin(
            &self,
            context: NorthwardInitContext,
        ) -> NorthwardResult<Box<dyn Plugin>> {
            if context.app_id <= 0 {
                return Err(ng_gateway_sdk::error::NorthwardError::ConfigurationError {
                    message: "test app id must be positive".into(),
                });
            }
            if self.fail_next_create.swap(false, Ordering::AcqRel) {
                return Err(ng_gateway_sdk::error::NorthwardError::ConfigurationError {
                    message: "test plugin rejected candidate configuration".into(),
                });
            }
            self.started.add_permits(1);
            self.release
                .acquire()
                .await
                .map_err(
                    |error| ng_gateway_sdk::error::NorthwardError::RuntimeError {
                        reason: error.to_string(),
                    },
                )?
                .forget();
            let (state, initial_reader) =
                watch::channel(ConnectionState::arc_now(Phase::Connected, 1));
            drop(initial_reader);
            Ok(Box::new(DelayedPlugin { state }))
        }
        fn convert_plugin_config(
            &self,
            config: serde_json::Value,
        ) -> NorthwardResult<Arc<dyn PluginConfig>> {
            if !config.is_object() {
                return Err(ng_gateway_sdk::error::NorthwardError::ConfigurationError {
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
                return Err(ng_gateway_sdk::error::NorthwardError::ConfigurationError {
                    message: "test plugin config type changed".into(),
                });
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancelled_http_waiter_does_not_detach_app_activation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options).await?;
        ng_gateway_storage::boot::initialize(&db).await?;
        let metrics = Arc::new(NGMetricsHub::new()?);
        let southward = Arc::new(NGSouthwardManager::new(
            Arc::new(DashMap::new()),
            Arc::clone(&metrics),
            Arc::new(Southward::default()),
            Arc::new(ng_gateway_sdk::revocation::Unavailable),
            Arc::new(ng_gateway_sdk::engineering::Unavailable),
        )?);
        let started = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let fail_next_create = Arc::new(AtomicBool::new(false));
        let plugins = Arc::new(DashMap::new());
        let factory: Arc<dyn PluginFactory + Send + Sync> = Arc::new(Factory {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            fail_next_create: Arc::clone(&fail_next_create),
        });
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
            db.clone(),
            tokio::runtime::Handle::current(),
            ExtensionStoreSettings::default(),
        )?;
        let (sender, event_receiver) = bounded(&metrics, "app-config-test-events", 4)?;
        let events = Arc::new(NorthwardEventsBus::new(sender, &Northward::default())?);
        let owner = AppConfigurationOwner::new(
            tokio::runtime::Handle::current(),
            db.clone(),
            Arc::clone(&manager),
            events,
            CancellationToken::new(),
            AppConfigurationSettings::default(),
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
        let mut waiter = tokio::spawn(async move { waiter_owner.create(create, 5_000).await });
        match tokio::time::timeout(Duration::from_secs(3), started.acquire()).await {
            Ok(Ok(permit)) => permit.forget(),
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => {
                let result = tokio::time::timeout(Duration::from_secs(1), &mut waiter).await??;
                return Err(format!("app did not enter native start: {result:?}").into());
            }
        }
        waiter.abort();
        assert!(matches!(waiter.await, Err(error) if error.is_cancelled()));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), owner.shutdown())
                .await
                .is_err()
        );
        release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(3), owner.shutdown()).await??;
        let app = ng_gateway_models::entities::app::Entity::find()
            .one(&db)
            .await?
            .ok_or("app missing after owned activation")?;
        assert_eq!(app.configuration_state, ConfigurationState::Active);
        assert_eq!(app.applied_revision, Some(1));
        let update_owner = AppConfigurationOwner::new(
            tokio::runtime::Handle::current(),
            db.clone(),
            Arc::clone(&manager),
            Arc::clone(&owner.events),
            CancellationToken::new(),
            AppConfigurationSettings::default(),
        )?;
        fail_next_create.store(true, Ordering::Release);
        assert!(update_owner
            .update(
                UpdateApp {
                    id: app.id,
                    name: "test updated".into(),
                    description: None,
                    config: serde_json::json!({"revision": 2}),
                    retry_policy: RetryPolicy::default(),
                    queue_policy: QueuePolicy::default(),
                    expected_revision: "1".into(),
                },
                5_000,
            )
            .await
            .is_err());
        let failed_update = ng_gateway_models::entities::app::Entity::find_by_id(app.id)
            .one(&db)
            .await?
            .ok_or("app disappeared after failed activation")?;
        assert_eq!(
            failed_update.configuration_state,
            ConfigurationState::Failed
        );
        assert_eq!(failed_update.desired_revision, 2);
        assert_eq!(failed_update.applied_revision, Some(1));
        update_owner.shutdown().await?;
        let delete_owner = AppConfigurationOwner::new(
            tokio::runtime::Handle::current(),
            db.clone(),
            Arc::clone(&manager),
            Arc::clone(&owner.events),
            CancellationToken::new(),
            AppConfigurationSettings::default(),
        )?;
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO app_ext(app_id,key,value) VALUES(?,?,?)",
            [app.id.into(), "fixture".into(), "{}".into()],
        ))
        .await?;
        db.execute(Statement::from_string(
            DatabaseBackend::Sqlite,
            "CREATE TEMP TRIGGER fail_app_ext_delete BEFORE DELETE ON app_ext BEGIN SELECT RAISE(ABORT,'fixture extension cleanup failure'); END",
        ))
        .await?;
        assert!(delete_owner.delete(app.id, "2".into()).await.is_err());
        let failed = ng_gateway_models::entities::app::Entity::find_by_id(app.id)
            .one(&db)
            .await?
            .ok_or("app disappeared after failed deletion")?;
        assert_eq!(failed.configuration_state, ConfigurationState::Failed);
        assert_eq!(failed.applied_revision, Some(3));
        assert_eq!(failed.status, Status::Disabled);
        db.execute(Statement::from_string(
            DatabaseBackend::Sqlite,
            "DROP TRIGGER fail_app_ext_delete",
        ))
        .await?;
        delete_owner.delete(app.id, "3".into()).await?;
        assert!(ng_gateway_models::entities::app::Entity::find_by_id(app.id)
            .one(&db)
            .await?
            .is_none());
        delete_owner.shutdown().await?;
        manager.shutdown().await?;
        drop(event_receiver);
        Ok(())
    }
}
