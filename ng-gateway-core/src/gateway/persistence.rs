//! Installed persistence dependencies consumed while preparing the gateway.

use ng_gateway_domain::ports::{
    app::{AppConfigurationStore, AppDeletionStore, AppQueueStore},
    app_sub::AppSubStore,
    authentication::AuthenticationStore,
    builtin_artifacts::BuiltinArtifactStore,
    channel_activation::ChannelActivationStore,
    channel_restoration::ChannelRestoration,
    commissioning::CommissioningStore,
    configuration_write::ConfigurationWriter,
    control_binding::ControlAuthorityStore,
    control_recovery::ControlRecoveryStore,
    driver_registration::{DriverArtifactReader, DriverRegistrationStore},
    engineering_publication::{EngineeringAssetReader, EngineeringCaptureStore},
    plugin_read::PluginArtifactReader,
    quota_journal::QuotaChanges,
};
use ng_gateway_repository::{
    action::read::SqliteActionReader,
    app_ext::AppExtensionStore,
    channel_configuration::read::SqliteChannelActivationReader,
    control_operation::{SqliteControlHistoryReader, SqliteControlOperations},
    engineering_publication::EngineeringPublicationStore,
    resource_alarm::SqliteQuotaAlarms,
    revocation::RevocationStore,
};
use std::sync::Arc;

/// Exact installed resources selected by the application composition root.
pub struct GatewayPersistence {
    /// Versioned commissioning data held by the same installed writer.
    pub commissioning: Arc<dyn CommissioningStore>,
    /// Credentials and authorization state from the installed identity store.
    pub authentication: Arc<dyn AuthenticationStore>,
    /// Previously admitted source artifacts used by engineering.
    pub engineering_assets: Arc<dyn EngineeringAssetReader>,
    /// Atomic storage of captured engineering documents and their receipts.
    pub engineering_capture: Arc<dyn EngineeringCaptureStore>,
    /// Durable control registration, progress, and terminal ownership.
    pub control_operations: Arc<SqliteControlOperations>,
    /// Owner of startup recovery and retained physical claims.
    pub control_recovery: Arc<dyn ControlRecoveryStore>,
    /// Atomic publication of the native artifact discovery result.
    pub builtin_artifacts: Arc<dyn BuiltinArtifactStore>,
    /// Installed driver identities for startup and runtime resolution.
    pub driver_artifacts: Arc<dyn DriverArtifactReader>,
    /// The installed certificate revocation store.
    pub revocations: RevocationStore,
    /// Installed northward artifact identities.
    pub plugin_artifacts: Arc<dyn PluginArtifactReader>,
    /// Storage for each native application's scoped values.
    pub app_extensions: AppExtensionStore,
    /// The original durable southward activation owner.
    pub channel_activation: Arc<dyn ChannelActivationStore>,
    /// Consistent desired topology for startup recovery.
    pub channel_restoration: Arc<dyn ChannelRestoration>,
    /// The owner of complete southward configuration mutations.
    pub configuration_writer: Arc<dyn ConfigurationWriter>,
    /// Atomic engineering publication and configuration updates.
    pub publication_writer: Arc<dyn EngineeringPublicationStore>,
    /// Durable physical control authorities and routes.
    pub control_authority: Arc<dyn ControlAuthorityStore>,
    /// The installed action bindings for control resolution.
    pub control_actions: Arc<SqliteActionReader>,
    /// The installed activation state required by control.
    pub control_activation: SqliteChannelActivationReader,
    /// The northward application configuration and revision owner.
    pub app_configuration: Arc<dyn AppConfigurationStore>,
    /// Atomic removal of an application and its dependants.
    pub app_deletion: Arc<dyn AppDeletionStore>,
    /// Durable edits of per-application queue policy.
    pub app_queue: Arc<dyn AppQueueStore>,
    /// Stored subscriptions and their activation reads.
    pub app_subscriptions: Arc<dyn AppSubStore>,
    /// The owner of driver registration and protected removal.
    pub driver_registrations: Arc<dyn DriverRegistrationStore>,
    /// Durable quota alarm evaluation and history.
    pub quota_alarms: Arc<SqliteQuotaAlarms>,
    /// The journal used for admission-policy application and recovery.
    pub quota_changes: QuotaChanges,
    /// Historical control snapshots in the original receiving domain.
    pub control_history: Arc<SqliteControlHistoryReader>,
}
