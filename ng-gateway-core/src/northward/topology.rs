//! Northward topology initialization helpers.
//!
//! This module extracts topology/bootstrap responsibilities from `northward/manager.rs` so the
//! manager can focus on hot-path routing and lifecycle orchestration.
//!
//! # Notes
//! - This is a control-plane path (low frequency).
//! - Avoid holding `DashMap` guards across `.await`.

use super::{
    super::lifecycle::StartPolicy,
    actor::{AppActor, AppActorParams, AppIo},
    alarm_monitor::ExtensionStoreSourceProbe,
    bus::NorthwardEventsBus,
    configuration::bounded_error,
    loader::NativeRegistration,
    manager::NGNorthwardManager,
    native::{configuration_outcome, configuration_start_error, AppInstance, NativeApp},
    observer::NorthwardAppObserverFactory,
    runtime_api::CoreNorthwardRuntimeApi,
    subscription_sync::{compute_sync_plan, SyncPlan},
};
use crate::{
    capability::InstalledDefinitions,
    native_operation::{ComponentBackend, OperationScope},
    northward::router::SubscriptionInfo,
};

use ng_gateway_domain::{
    domain::{
        app::{AppActivation, AppPolicies},
        app_sub::AppSubInfo,
    },
    enums::common::Status,
    error::{storage::StorageError, NGError, NGResult},
    lifecycle::StartupContext,
    ports::app::{AppActivationUpdate, AppConfigurationStore, AppStartupRow},
    settings::Settings,
};
use ng_gateway_native::{
    extension::ExtensionStoreProvider, ingress::NorthwardIngressProvider,
    northward_instance::NorthwardServices, observer::ObserverProvider, operation::NativeObject,
    point_metadata::PointMetadataProvider, runtime_changes::RuntimeChangeProvider,
};
use ng_gateway_repository::resource_alarm::SqliteQuotaAlarms;
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::{
    ffi::northward_instance::NorthwardIdentity,
    installation::InstallationRoot,
    northward::{NorthwardInitContext, PluginConfig, PluginFactory},
    supervision::observer::{NorthwardObserverLabels, ObserverFactory},
};
use std::{env, sync::Arc};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

enum AppConfiguration<'a> {
    Native {
        registration: &'a NativeRegistration,
        scope: OperationScope,
        value: Shared<NativeObject>,
    },
    Linked {
        factory: &'a Shared<dyn PluginFactory>,
        value: Arc<dyn PluginConfig>,
    },
}

impl NGNorthwardManager {
    /// Start actors from installed topology and record each original revision.
    pub(super) async fn initialize_topology(
        &self,
        northward_events_bus: &Arc<NorthwardEventsBus>,
        configuration: &dyn AppConfigurationStore,
        alarms: Arc<SqliteQuotaAlarms>,
        settings: &Settings,
        context: &StartupContext,
    ) -> NGResult<()> {
        context.check()?;
        self.extension_store_hub.start(context).await?;
        self.quota_alarms
            .start(
                alarms,
                self.extension_store_hub.clone(),
                &self.host_runtime,
                context,
                ExtensionStoreSourceProbe::new(settings.clone(), self.allocation_budget.clone()),
                Arc::clone(&self.metrics_hub),
            )
            .await?;
        let mut started = 0;
        let mut failed = 0;
        let mut after = None;
        loop {
            context.check()?;
            let Some(row) = configuration.next_startup_app(after).await? else {
                break;
            };
            let AppStartupRow {
                activation,
                subscription,
                storage: _storage,
            } = row;
            let app = activation?;
            after = Some(app.id);
            context.check()?;
            let revision = app.revision;
            configuration
                .record_activation(app.id, revision, AppActivationUpdate::Activating)
                .await
                .map_err(|error| NGError::ConfigurationError(Self::activation_diagnostic(error)))?;
            if app.status == Status::Disabled {
                configuration
                    .record_activation(app.id, revision, AppActivationUpdate::Applied(app.status))
                    .await
                    .map_err(|error| {
                        NGError::ConfigurationError(Self::activation_diagnostic(error))
                    })?;
                continue;
            }
            let activation = async {
                self.create_app_with_policy(
                    &app,
                    subscription?,
                    Arc::clone(northward_events_bus),
                    CancellationToken::new(),
                    StartPolicy::BackgroundConnection,
                )
                .await
            }
            .await;
            match activation {
                Ok(()) => {
                    if let Err(error) = configuration
                        .record_activation(
                            app.id,
                            revision,
                            AppActivationUpdate::Applied(app.status),
                        )
                        .await
                    {
                        self.stop_and_remove_app(app.id).await?;
                        return Err(NGError::ConfigurationError(Self::activation_diagnostic(
                            error,
                        )));
                    }
                    started += 1;
                    info!(app_id = app.id, "Northward actor started asynchronously");
                }
                Err(error) => {
                    configuration
                        .record_activation(
                            app.id,
                            revision,
                            AppActivationUpdate::Failed(&bounded_error(&error.to_string())),
                        )
                        .await
                        .map_err(|write_error| {
                            let detail = Self::activation_diagnostic(write_error);
                            NGError::ConfigurationError(format!(
                                "app {} restore failed: {error}; could not persist failure: {detail}",
                                app.id
                            ))
                        })?;
                    failed += 1;
                    error!(app_id = app.id, %error, "Northward application activation failed");
                }
            }
        }

        info!(
            "Northward topology initialized: {} started, {} failed",
            started, failed
        );

        Ok(())
    }

    fn activation_diagnostic(error: NGError) -> String {
        match error {
            NGError::ConfigurationConflict(detail) | NGError::ConfigurationError(detail) => detail,
            other => other.to_string(),
        }
    }

    /// Install an unstarted app against the verified image and current host services.
    async fn create_app_actor(
        &self,
        app: &AppActivation,
        events: &Arc<NorthwardEventsBus>,
        shutdown_token: CancellationToken,
    ) -> NGResult<Arc<AppActor>> {
        let configuration_revision = app.revision;
        let policies = AppPolicies::decode(&app.retry_policy, &app.queue_policy)
            .map_err(StorageError::database)?;
        let registration = self
            .plugin_registry
            .get(&app.plugin_id)
            .map(|registration| Arc::clone(registration.value()))
            .ok_or_else(|| {
                NGError::ConfigurationError(format!("Plugin {} is unavailable", app.plugin_id))
            })?;
        let configuration = match registration.factory.backend() {
            ComponentBackend::Native(registration) => {
                let scope = OperationScope::new()?;
                let value = scope
                    .convert(&registration.factory, &app.config, None)
                    .await?;
                AppConfiguration::Native {
                    registration,
                    scope,
                    value,
                }
            }
            ComponentBackend::Fixture(factory) => AppConfiguration::Linked {
                value: factory
                    .convert_plugin_config(app.config.clone())
                    .map_err(|error| NGError::ConfigurationError(error.to_string()))?,
                factory,
            },
        };

        let (events_tx, events_rx) = mpsc::channel(1024);
        let io = AppIo::new(
            &self.metrics_hub,
            app.id,
            app.plugin_id,
            policies.queue,
            self.router.app_route_generation(app.id),
        )?;
        let observers = Arc::new(NorthwardAppObserverFactory::new(
            app.id,
            &io,
            policies.queue,
        ));
        let runtime = Arc::new(CoreNorthwardRuntimeApi::new(
            Arc::clone(&self.southward_manager),
            Arc::clone(&self.router),
            app.id,
            configuration_revision,
            self.plugin_budget.clone(),
        ));
        let (plugin, capabilities) = match configuration {
            AppConfiguration::Native {
                registration: native,
                scope,
                value,
            } => {
                let generation = scope.generation();
                let original = &self.allocation_budget;
                let events = Arc::clone(events);
                let services = NorthwardServices {
                    app_id: app.id,
                    extension: ExtensionStoreProvider::new(
                        self.host_runtime.clone(),
                        original,
                        generation,
                        Arc::new(self.extension_store_hub.scoped(app.id)),
                    )?,
                    metadata: PointMetadataProvider::new(original, runtime.clone())?,
                    changes: RuntimeChangeProvider::new(
                        original,
                        self.host_runtime.clone(),
                        generation,
                        runtime,
                    )?,
                    observer: ObserverProvider::new(
                        original,
                        observers.create_northward(NorthwardObserverLabels {
                            app_id: app.id,
                            plugin_kind: Arc::from(registration.identity().plugin_type.as_str()),
                        }),
                    )?,
                    ingress: NorthwardIngressProvider::new(
                        original,
                        self.host_runtime.clone(),
                        generation,
                        events_tx,
                        Arc::new(move || events.max_event_bytes()),
                    )?,
                };
                let services = Shared::try_new(original, || services)?;
                let identity = NorthwardIdentity {
                    app_name: app.name.as_str(),
                    retry_policy: policies.retry,
                };
                let operation = native
                    .factory
                    .create_northward_instance(scope.key()?, value, &identity, services)
                    .map_err(configuration_start_error)?;
                let outcome = configuration_outcome(operation, None).await?;
                let object = outcome.object.ok_or_else(|| {
                    NGError::ConfigurationError(
                        "native northward factory returned no application".into(),
                    )
                })?;
                (
                    NativeApp::admit(original, object, scope)?,
                    InstalledDefinitions::Native(Arc::clone(&native.capabilities)),
                )
            }
            AppConfiguration::Linked { factory, value } => {
                let plugin = factory
                    .create_plugin({
                        let allocation_budget = self.plugin_budget.clone();
                        NorthwardInitContext {
                            installation_root: InstallationRoot::new(
                                &env::current_dir()?,
                                &allocation_budget,
                            )?,
                            allocation_budget,
                            extension_store: Arc::new(self.extension_store_hub.scoped(app.id)),
                            app_id: app.id,
                            app_name: app.name.to_owned(),
                            config: value,
                            events_tx: events_tx.into(),
                            runtime,
                            retry_policy: policies.retry,
                            observer_factory: observers,
                        }
                    })
                    .await
                    .map_err(|error| NGError::Error(format!("Plugin creation failed: {error}")))?;
                (
                    AppInstance::fixture(plugin),
                    InstalledDefinitions::Linked(factory.capabilities()),
                )
            }
        };
        info!(
            app_id = app.id,
            plugin_id = app.plugin_id,
            "Plugin created for app"
        );
        Ok(Arc::new(AppActor::new(AppActorParams {
            original: self.allocation_budget.clone(),
            reply_budget: self.plugin_budget.clone(),
            host_runtime: self.host_runtime.clone(),
            app_id: app.id,
            app_name: app.name.to_owned(),
            plugin_id: app.plugin_id,
            configuration_revision,
            capabilities,
            plugin,
            events_rx,
            queue_policy: policies.queue,
            shutdown_token,
            io,
            manager: Some(self.owner.clone()),
        })?))
    }

    /// Prepare app runtime: create actor + update router + compute sync plan.
    pub(super) async fn prepare_app_runtime(
        &self,
        app: &AppActivation,
        sub: Option<AppSubInfo>,
        events: &Arc<NorthwardEventsBus>,
        shutdown_token: CancellationToken,
    ) -> NGResult<(Arc<AppActor>, Option<SyncPlan>)> {
        // Receiving storage and fallible plans precede the actual actor factory.
        let has_route = sub
            .as_ref()
            .is_some_and(|sub| sub.all_devices || sub.device_ids.is_some());
        let sub = sub
            .as_ref()
            .map(|sub| {
                SubscriptionInfo::new(
                    &self.allocation_budget,
                    app.id,
                    sub.all_devices,
                    sub.device_ids.as_deref(),
                    sub.priority,
                )
            })
            .transpose()?;
        let pending_plan = sub
            .as_ref()
            .filter(|_| has_route)
            .map(|current| {
                let previous = self.router.get_subscription_info(app.id);
                compute_sync_plan(
                    &self.allocation_budget,
                    &self.subscription_tracker,
                    app.id,
                    previous.as_ref(),
                    current,
                )
            })
            .transpose()?
            .flatten();
        let actor = self.create_app_actor(app, events, shutdown_token).await?;
        if let Some(sub) = sub {
            self.router.update(sub)?;
            actor.sync_route_generation(self.router.app_route_generation(app.id))?;
        }

        Ok((actor, pending_plan))
    }
}
