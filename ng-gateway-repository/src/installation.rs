//! Startup ownership of an installed repository and its physical SQLite pool.

use crate::{
    action::read::SqliteActionReader,
    app::AppRepository,
    app_ext::AppExtensionStore,
    app_sub::AppSubRepository,
    artifact_journal::PublicationAuthority,
    branding::SqliteBranding,
    channel_configuration::{read::SqliteChannelActivationReader, SqliteChannelConfiguration},
    commissioning::SqliteCommissioning,
    configuration_conflicts::SqliteConfigurationConflicts,
    control_authority::SqliteControlBindings,
    control_operation::{
        recovery::SqliteControlRecovery, SqliteControlHistoryReader, SqliteControlOperations,
    },
    driver::InstalledDriverCatalog,
    engineering_publication::{EngineeringPublicationStore, SqlitePublicationStore},
    menu::MenuRepository,
    persistence::{
        app::Entity as App, auth_session::SqliteAuthentication, channel::Entity as Channel,
        installation::initialize, resource_quota::SqliteQuotaJournal,
    },
    plugin::InstalledPluginCatalog,
    process_run::RunJournal,
    resource_alarm::SqliteQuotaAlarms,
    revocation::RevocationStore,
    role::SqliteRoleReader,
    topology::SqliteTopologyReader,
    user::SqliteUserProfile,
    writer::SqliteWriter,
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::commissioning::limits::CommissioningSettings,
    error::{init::InitContextError, storage::StorageError, NGError, NGResult, StorageResult},
    lifecycle::installation::DatabaseOpen,
    ports::{
        action::ActionReader,
        app::{
            AppConfigurationStore, AppDeletionStore, AppQueueReader, AppQueueStore,
            AppReferenceReader,
        },
        app_read::AppReader,
        app_sub::{AppSubReader, AppSubStore},
        authentication::AuthenticationStore,
        branding::{BrandingReader, BrandingWriter},
        channel_activation::ChannelActivationStore,
        channel_restoration::ChannelRestoration,
        commissioning::CommissioningStore,
        configuration_conflicts::ConfigurationConflicts,
        configuration_write::ConfigurationWriter,
        control_binding::{ControlAuthorityStore, ControlBindingReader},
        control_history::ControlHistoryReader,
        control_recovery::ControlRecoveryStore,
        driver_read::DriverReader,
        driver_registration::{DriverArtifactReader, DriverRegistrationStore},
        driver_template::DriverTemplateReader,
        engineering_publication::{
            EngineeringAssetReader, EngineeringCaptureStore, EngineeringPublicationReader,
        },
        logging::ScopedLogTargets,
        menu::MenuReader,
        plugin_read::{PluginArtifactReader, PluginReader},
        plugin_registration::PluginRegistrationStore,
        quota_alarm::{QuotaAlarmReader, QuotaAlarmWriter},
        quota_journal::QuotaChanges,
        role::{RoleCodeConflicts, RoleReader},
        topology::TopologyReader,
        user_profile::UserProfileReader,
    },
    settings::Sqlite,
};
use ng_gateway_runtime::execution::ProcessMemory;
use ng_gateway_storage::{installation::InstallationLease, SqliteStorage};
use sea_orm::{DatabaseConnection, EntityTrait};
use std::sync::Arc;

/// An installed repository retains ownership of its one physical pool.
pub struct SqliteRepository {
    storage: SqliteStorage,
    pub(crate) artifact_authority: PublicationAuthority,
    pub(crate) writer: Arc<SqliteWriter>,
    apps: Arc<AppRepository>,
    plugins: Arc<InstalledPluginCatalog>,
    drivers: Arc<InstalledDriverCatalog>,
    app_extensions: AppExtensionStore,
    subscriptions: Arc<AppSubRepository>,
    actions: Arc<SqliteActionReader>,
    channel_configuration: Arc<SqliteChannelConfiguration>,
    configuration_conflicts: Arc<dyn ConfigurationConflicts>,
    topology: Arc<SqliteTopologyReader>,
    authentication: Arc<SqliteAuthentication>,
    publication_store: Arc<SqlitePublicationStore>,
    branding: Arc<SqliteBranding>,
    menu: Arc<dyn MenuReader>,
    roles: Arc<dyn RoleReader>,
    user_profiles: Arc<dyn UserProfileReader>,
    role_code_conflicts: Arc<dyn RoleCodeConflicts>,
    quota_alarms: Arc<SqliteQuotaAlarms>,
    quota_changes: QuotaChanges,
    control_bindings: Arc<SqliteControlBindings>,
    control_history: Arc<SqliteControlHistoryReader>,
    control_recovery: Arc<dyn ControlRecoveryStore>,
    control_operations: Arc<SqliteControlOperations>,
    scoped_log_targets: Arc<dyn ScopedLogTargets>,
}

struct SqliteLogTargets {
    db: DatabaseConnection,
}

#[async_trait]
impl ScopedLogTargets for SqliteLogTargets {
    async fn app_exists(&self, id: i32) -> StorageResult<bool> {
        Ok(App::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(StorageError::database)?
            .is_some())
    }

    async fn channel_exists(&self, id: i32) -> StorageResult<bool> {
        Ok(Channel::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(StorageError::database)?
            .is_some())
    }
}

impl SqliteRepository {
    /// Bind commissioning to the authorized installation's single writer and read pool.
    pub fn commissioning_store(
        &self,
        limits: Arc<CommissioningSettings>,
    ) -> Arc<dyn CommissioningStore> {
        Arc::new(SqliteCommissioning::new(
            self.storage.connection().clone(),
            Arc::clone(&self.writer),
            limits,
        ))
    }

    /// Open the installation-bound run journal on this process' writer.
    pub fn run_journal(&self) -> NGResult<RunJournal> {
        Ok(RunJournal::new(
            Arc::clone(&self.writer),
            self.retain_run_lease()?,
        ))
    }

    /// App editing and activation use this installation's original pool.
    pub fn app_configuration_store(&self) -> Arc<dyn AppConfigurationStore> {
        Arc::clone(&self.apps) as Arc<dyn AppConfigurationStore>
    }

    /// Read native driver identities from the installed catalogue.
    pub fn driver_artifacts(&self) -> Arc<dyn DriverArtifactReader> {
        Arc::clone(&self.drivers) as Arc<dyn DriverArtifactReader>
    }

    /// Install a fresh catalog or validate the exact existing gateway installation.
    #[tracing::instrument(name = "open-sqlite-storage", skip_all)]
    pub async fn open(
        config: &Sqlite,
        memory: ProcessMemory,
        access: DatabaseOpen,
    ) -> NGResult<Self, InitContextError> {
        Self::install(SqliteStorage::connect(config, memory, access).await?).await
    }

    /// Complete installation and transfer an owned physical pool to its persistence ports.
    pub async fn install(storage: SqliteStorage) -> NGResult<Self, InitContextError> {
        let access = storage.access();
        let mut storage = storage
            .initialize(async move |connection| {
                initialize(connection, access)
                    .await
                    .map_err(StorageError::database)
                    .map_err(NGError::from)
            })
            .await?;
        let writer = match storage.take_writer() {
            Some(connection) => SqliteWriter::start(
                connection,
                storage.connection().clone(),
                storage.writer_limits(),
                storage.runtime_budget(),
            )
            .map_err(|cause| InitContextError::Component {
                stage: "SQLite writer admission",
                cause: Box::new(cause),
            })?,
            None => SqliteWriter::read_only(),
        };
        let artifact_authority = PublicationAuthority::from_storage(&storage).map_err(|cause| {
            InitContextError::Component {
                stage: "native artifact installation authority",
                cause: Box::new(cause),
            }
        })?;
        let apps = Arc::new(AppRepository::new(
            storage.connection().clone(),
            Arc::clone(&writer),
        ));
        let plugins = Arc::new(InstalledPluginCatalog::new(
            storage.connection().clone(),
            Arc::clone(&writer),
            artifact_authority.clone(),
        ));
        let drivers = Arc::new(InstalledDriverCatalog::new(
            storage.connection().clone(),
            Arc::clone(&writer),
            artifact_authority.clone(),
        ));
        let app_extensions =
            AppExtensionStore::new(storage.connection().clone(), Arc::clone(&writer));
        let subscriptions = Arc::new(AppSubRepository::new(
            storage.connection().clone(),
            Arc::clone(&writer),
        ));
        let actions = Arc::new(SqliteActionReader::new(storage.connection().clone()));
        let channel_configuration = Arc::new(SqliteChannelConfiguration::new(
            storage.connection().clone(),
            Arc::clone(&writer),
        ));
        let configuration_conflicts = Arc::new(SqliteConfigurationConflicts::new(
            storage.connection().clone(),
        ));
        let topology = Arc::new(SqliteTopologyReader::new(storage.connection().clone()));
        let authentication = Arc::new(SqliteAuthentication::new(
            storage.connection().clone(),
            Arc::clone(&writer),
        ));
        let publication_store = Arc::new(SqlitePublicationStore::new(
            storage.connection().clone(),
            Arc::clone(&writer),
        ));
        let branding = Arc::new(SqliteBranding::new(
            storage.connection().clone(),
            Arc::clone(&writer),
        ));
        let menu = Arc::new(MenuRepository::new(storage.connection().clone()));
        let roles = Arc::new(SqliteRoleReader::new(storage.connection().clone()));
        let user_profiles = Arc::new(SqliteUserProfile::new(storage.connection().clone()));
        let quota_alarms = Arc::new(SqliteQuotaAlarms::new(
            storage.connection().clone(),
            Arc::clone(&writer),
        ));
        let quota_changes = QuotaChanges::new(Arc::new(SqliteQuotaJournal::new(
            storage.connection().clone(),
            Arc::clone(&writer),
        )));
        let control_bindings = Arc::new(SqliteControlBindings::new(
            storage.connection().clone(),
            Arc::clone(&writer),
        ));
        let control_history = Arc::new(SqliteControlHistoryReader::new(
            storage.connection().clone(),
        ));
        let control_recovery = Arc::new(SqliteControlRecovery::new(Arc::clone(&writer)));
        let control_operations = Arc::new(SqliteControlOperations::new(
            storage.connection().clone(),
            Arc::clone(&writer),
        ));
        let scoped_log_targets = Arc::new(SqliteLogTargets {
            db: storage.connection().clone(),
        });
        Ok(Self {
            artifact_authority,
            storage,
            writer,
            apps,
            plugins,
            drivers,
            app_extensions,
            subscriptions,
            actions,
            channel_configuration,
            configuration_conflicts,
            topology,
            authentication,
            publication_store,
            branding,
            menu,
            role_code_conflicts: Arc::clone(&roles) as Arc<dyn RoleCodeConflicts>,
            roles,
            user_profiles,
            quota_alarms,
            quota_changes,
            control_bindings,
            control_history,
            control_recovery,
            control_operations,
            scoped_log_targets,
        })
    }

    /// Retain the app extension owner of this exact catalog pool.
    pub fn app_extensions(&self) -> AppExtensionStore {
        self.app_extensions.clone()
    }

    /// Hand the revocation authority access to the existing installed SQLite pool.
    pub fn revocation_store(&self) -> RevocationStore {
        RevocationStore::new(self.storage.connection().clone(), Arc::clone(&self.writer))
    }

    /// Retain the concrete installed alarm owner for the lifecycle sampler.
    pub fn quota_alarms(&self) -> Arc<SqliteQuotaAlarms> {
        Arc::clone(&self.quota_alarms)
    }

    /// Return the writer on this exact installed catalog pool.
    pub fn publication_writer(&self) -> Arc<dyn EngineeringPublicationStore> {
        Arc::clone(&self.publication_store) as Arc<dyn EngineeringPublicationStore>
    }

    /// Stage startup restoration using this installation's SQLite writer.
    pub fn channel_restoration(&self) -> Arc<dyn ChannelRestoration> {
        Arc::clone(&self.channel_configuration) as Arc<dyn ChannelRestoration>
    }

    /// Commit topology changes against the same installed writer as recovery.
    pub fn configuration_writer(&self) -> Arc<dyn ConfigurationWriter> {
        Arc::clone(&self.channel_configuration) as Arc<dyn ConfigurationWriter>
    }

    /// Read and apply activation outcomes using this installation's channel owner.
    pub fn channel_activation_store(&self) -> Arc<dyn ChannelActivationStore> {
        Arc::clone(&self.channel_configuration) as Arc<dyn ChannelActivationStore>
    }

    /// Retain the installed action reader for complete control resolution.
    pub fn control_actions(&self) -> Arc<SqliteActionReader> {
        Arc::clone(&self.actions)
    }

    /// Provide the installed authority and route store for retained control operations.
    pub fn control_authority(&self) -> Arc<dyn ControlAuthorityStore> {
        Arc::clone(&self.control_bindings) as Arc<dyn ControlAuthorityStore>
    }

    /// Bind control activation reads to this installation's existing SQLite pool.
    pub fn channel_activation(&self) -> SqliteChannelActivationReader {
        SqliteChannelActivationReader::new(self.storage.connection().clone())
    }

    /// Bind durable execution and progress to this installation's operation owner.
    pub fn control_operations(&self) -> Arc<SqliteControlOperations> {
        Arc::clone(&self.control_operations)
    }

    /// Return the history reader on this exact installed catalog pool.
    pub fn control_history(&self) -> Arc<SqliteControlHistoryReader> {
        Arc::clone(&self.control_history)
    }

    /// Borrow the installed pool within the persistence implementation.
    pub(crate) fn connection(&self) -> &DatabaseConnection {
        self.storage.connection()
    }

    /// Provide the installed repository's application deletion capability.
    pub fn app_deletion(&self) -> Arc<dyn AppDeletionStore> {
        Arc::clone(&self.apps) as Arc<dyn AppDeletionStore>
    }

    /// Read app queue policy and receipts from this installed pool.
    pub fn app_queue_reader(&self) -> Arc<dyn AppQueueReader> {
        Arc::clone(&self.apps) as Arc<dyn AppQueueReader>
    }

    /// Commit app queue policy with its original receipt in this installed pool.
    pub fn app_queue_store(&self) -> Arc<dyn AppQueueStore> {
        Arc::clone(&self.apps) as Arc<dyn AppQueueStore>
    }

    /// Provide the installed repository's subscription capability.
    pub fn app_subscriptions(&self) -> Arc<dyn AppSubStore> {
        Arc::clone(&self.subscriptions) as Arc<dyn AppSubStore>
    }

    /// Read application projections from the installed repository.
    pub fn app_reader(&self) -> Arc<dyn AppReader> {
        Arc::clone(&self.apps) as Arc<dyn AppReader>
    }

    /// Read persisted plugin usage from the installed application catalog.
    pub fn app_reference_reader(&self) -> Arc<dyn AppReferenceReader> {
        Arc::clone(&self.apps) as Arc<dyn AppReferenceReader>
    }

    /// Read complete plugin records from the installed catalogue.
    pub fn plugin_reader(&self) -> Arc<dyn PluginReader> {
        Arc::clone(&self.plugins) as Arc<dyn PluginReader>
    }

    /// Resolve artifacts from this installation before native registration.
    pub fn plugin_artifacts(&self) -> Arc<dyn PluginArtifactReader> {
        Arc::clone(&self.plugins) as Arc<dyn PluginArtifactReader>
    }

    /// Write plugin registrations through this installation's catalogue.
    pub fn plugin_registrations(&self) -> Arc<dyn PluginRegistrationStore> {
        Arc::clone(&self.plugins) as Arc<dyn PluginRegistrationStore>
    }

    /// Read management projections from the installed driver catalogue.
    pub fn driver_reader(&self) -> Arc<dyn DriverReader> {
        Arc::clone(&self.drivers) as Arc<dyn DriverReader>
    }

    /// Persist driver registrations through this installation's physical pool.
    pub fn driver_registrations(&self) -> Arc<dyn DriverRegistrationStore> {
        Arc::clone(&self.drivers) as Arc<dyn DriverRegistrationStore>
    }

    /// Read installed driver schemas through this repository's physical pool.
    pub fn driver_template_reader(&self) -> Arc<dyn DriverTemplateReader> {
        Arc::clone(&self.drivers) as Arc<dyn DriverTemplateReader>
    }

    /// Read subscription projections from the installed repository.
    pub fn app_sub_reader(&self) -> Arc<dyn AppSubReader> {
        Arc::clone(&self.subscriptions) as Arc<dyn AppSubReader>
    }

    /// Read actions from the installed physical pool.
    pub fn action_reader(&self) -> Arc<dyn ActionReader> {
        Arc::clone(&self.actions) as Arc<dyn ActionReader>
    }

    /// Read conflict checks through the installed configuration pool.
    pub fn configuration_conflicts(&self) -> Arc<dyn ConfigurationConflicts> {
        Arc::clone(&self.configuration_conflicts)
    }

    /// Observe configured topology from the installed physical pool.
    pub fn topology_reader(&self) -> Arc<dyn TopologyReader> {
        Arc::clone(&self.topology) as Arc<dyn TopologyReader>
    }

    /// Provide the installed authentication storage associated with this pool.
    pub fn authentication_store(&self) -> Arc<dyn AuthenticationStore> {
        Arc::clone(&self.authentication) as Arc<dyn AuthenticationStore>
    }

    /// Provide immutable engineering asset reads from the original installed pool.
    pub fn engineering_asset_reader(&self) -> Arc<dyn EngineeringAssetReader> {
        Arc::clone(&self.publication_store) as Arc<dyn EngineeringAssetReader>
    }

    /// Provide current engineering publication reads on the installed catalog pool.
    pub fn engineering_publication_reader(&self) -> Arc<dyn EngineeringPublicationReader> {
        Arc::clone(&self.publication_store) as Arc<dyn EngineeringPublicationReader>
    }

    /// Return the installed source capture and registration port.
    pub fn engineering_capture_store(&self) -> Arc<dyn EngineeringCaptureStore> {
        Arc::clone(&self.publication_store) as Arc<dyn EngineeringCaptureStore>
    }

    /// Provide the installed repository's branding mutation capability.
    pub fn branding_writer(&self) -> Arc<dyn BrandingWriter> {
        Arc::clone(&self.branding) as Arc<dyn BrandingWriter>
    }

    /// Read the original branding rows from this installed repository.
    pub fn branding_reader(&self) -> Arc<dyn BrandingReader> {
        Arc::clone(&self.branding) as Arc<dyn BrandingReader>
    }

    /// Read the original menu rows from this installed repository.
    pub fn menu_reader(&self) -> Arc<dyn MenuReader> {
        Arc::clone(&self.menu)
    }

    /// Read role projections from this installed repository.
    pub fn role_reader(&self) -> Arc<dyn RoleReader> {
        Arc::clone(&self.roles)
    }

    /// Read profile and user existence through the installed repository.
    pub fn user_profile_reader(&self) -> Arc<dyn UserProfileReader> {
        Arc::clone(&self.user_profiles)
    }

    /// Read retained quota alarms through the installed repository.
    pub fn quota_alarm_reader(&self) -> Arc<dyn QuotaAlarmReader> {
        Arc::clone(&self.quota_alarms) as Arc<dyn QuotaAlarmReader>
    }

    /// Write quota alarms through the same installed persistence owner.
    pub fn quota_alarm_writer(&self) -> Arc<dyn QuotaAlarmWriter> {
        Arc::clone(&self.quota_alarms) as Arc<dyn QuotaAlarmWriter>
    }

    /// Retain typed access to the same installed quota journal.
    pub fn quota_changes(&self) -> QuotaChanges {
        self.quota_changes.clone()
    }

    /// Check role-code conflicts in this installed repository.
    pub fn role_code_conflicts(&self) -> Arc<dyn RoleCodeConflicts> {
        Arc::clone(&self.role_code_conflicts)
    }

    /// Provide the installed read-only authority and route projection.
    pub fn control_binding_reader(&self) -> Arc<dyn ControlBindingReader> {
        Arc::clone(&self.control_bindings) as Arc<dyn ControlBindingReader>
    }

    /// Return the retained operation history reader installed over this database.
    pub fn control_history_reader(&self) -> Arc<dyn ControlHistoryReader> {
        Arc::clone(&self.control_history) as Arc<dyn ControlHistoryReader>
    }

    /// Provide the installed store's durable startup recovery transaction.
    pub fn control_recovery(&self) -> Arc<dyn ControlRecoveryStore> {
        Arc::clone(&self.control_recovery)
    }

    /// Resolve scoped logging resources through this installed repository.
    pub fn scoped_log_targets(&self) -> Arc<dyn ScopedLogTargets> {
        Arc::clone(&self.scoped_log_targets)
    }

    /// Transfer a live installation lease to the process that owns this run's final report.
    pub fn retain_run_lease(&self) -> NGResult<InstallationLease> {
        self.storage.retain_run_lease()
    }

    /// Gracefully closes all database connections and performs cleanup.
    pub async fn close(&self) -> NGResult<()> {
        let _retired_publications = self.artifact_authority.retire().await;
        let writer = self.writer.shutdown().await;
        let storage = self.storage.close().await;
        writer.map_err(StorageError::database)?;
        storage
    }
}
