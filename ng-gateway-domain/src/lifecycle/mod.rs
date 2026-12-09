//! Original application activation witnesses shared by actual component owners.

use ng_gateway_models::lifecycle::{ProcessInspection, TaskExit, TaskSpec};
pub mod host_build;
pub mod installation;
pub mod tasks;

use crate::{
    authentication::AuthenticationAuthority,
    error::{lifecycle::StartupInterrupted, NGResult},
    lifecycle::tasks::ProcessTasks,
    ports::{
        action::ActionReader,
        app::{AppQueueReader, AppReferenceReader},
        app_read::AppReader,
        app_sub::AppSubReader,
        branding::BrandingReader,
        capability::Capabilities,
        configuration_conflicts::ConfigurationConflicts,
        control_binding::ControlBindingReader,
        control_history::ControlHistoryReader,
        control_operations::ControlOperations,
        driver_read::DriverReader,
        driver_registration::DriverRegistrationStore,
        driver_template::DriverTemplateReader,
        engineering::Engineering,
        engineering_publication::EngineeringPublication,
        logging::{ScopedLogTargets, ScopedLogging},
        menu::MenuReader,
        metrics::MetricsSource,
        network::NetworkStarter,
        observation::RuntimeObservationPort,
        plugin_read::{PluginArtifactReader, PluginReader},
        plugin_registration::PluginRegistrationStore,
        quota_alarm::{QuotaAlarmReader, QuotaAlarmWriter},
        quota_journal::QuotaChanges,
        role::{RoleCodeConflicts, RoleReader},
        runtime_quotas::RuntimeQuotas,
        topology::TopologyReader,
        user_profile::UserProfileReader,
    },
    ActionRuntimeCmd, AppRuntimeCmd, AppSubRuntimeCmd, ChannelRuntimeCmd, DeviceRuntimeCmd,
    DriverRuntimeCmd, NorthwardManager, PluginRuntimeCmd, PointRuntimeCmd, SouthwardManager,
};
use ng_gateway_runtime::{
    allocation::Shared,
    cancellation::Cancellation,
    execution::{ProcessMemory, RuntimeContext},
};
use std::{io::Result as StdResult, sync::Arc, time::Instant};

/// Read-only admission observed from the original application process.
pub trait ApplicationReadiness: Send + Sync + 'static {
    /// Whether the process currently accepts business requests.
    fn is_ready(&self) -> bool;
}

/// Diagnostics from the installed supervisor. Probes do not grant management or control access.
pub trait ProcessInspectionSource: Send + Sync {
    /// Whether the supervisor and critical execution loops have recently answered a challenge.
    fn is_live(&self) -> bool;
    /// Bound the response backing before copying any live task identity.
    fn task_limit(&self) -> usize;
    /// Copy bounded instance facts while each owner retains its actual task and cause.
    fn visit_tasks(&self, visitor: &mut dyn FnMut(TaskSpec, Option<TaskExit>)) -> StdResult<()>;
    /// Read a bounded snapshot for an authorized operator.
    fn inspect(&self) -> ProcessInspection;
}

/// Activation cannot create a fresh cancellation source or extend its deadline.
#[derive(Clone)]
pub struct StartupContext {
    /// The original process startup deadline, created once before activation.
    pub deadline: Instant,
    /// Canonical runtime cancellation, shared with the process owner.
    pub cancellation: Cancellation,
}

impl StartupContext {
    /// Check admission and publication against the same original witnesses.
    pub fn check(&self) -> NGResult<()> {
        if self.cancellation.is_cancelled() {
            return Err(StartupInterrupted::Cancelled.into());
        }
        if Instant::now() >= self.deadline {
            return Err(StartupInterrupted::Deadline {
                deadline: self.deadline,
            }
            .into());
        }
        Ok(())
    }
}

/// Original process witnesses needed to prepare the HTTP service.
pub struct WebStartup {
    /// Original process readiness, execution, and host service owners.
    pub infrastructure: WebInfrastructure,
    /// Installed user and role projections used by management.
    pub identity: WebIdentity,
    /// Installed driver catalogue, templates, and registration.
    pub southward: WebSouthward,
    /// Installed channel, device, point, and action observations.
    pub configuration: WebConfiguration,
    /// Installed control authority and operation history.
    pub control: WebControl,
    /// The original quota alarm repository ports.
    pub alarm: WebAlarm,
    /// Installed application and plugin services.
    pub northward: WebNorthward,
    /// Branding, menus, and host scoped logging.
    pub management: WebManagement,
}

/// Original process readiness, execution, and host service owners.
pub struct WebInfrastructure {
    /// Composition authority for separately bounded HTTP, UI, TLS and repair storage.
    pub memory: ProcessMemory,
    /// Admission and real join of the HTTP server component.
    pub tasks: ProcessTasks,
    /// Critical owner liveness and authorized run diagnostics.
    pub inspection: Shared<dyn ProcessInspectionSource>,
    /// Observe the same process that admits HTTP requests.
    pub readiness: Shared<dyn ApplicationReadiness>,
    /// Retain the original deadline and cancellation during HTTP activation.
    pub startup: StartupContext,
    /// Run HTTP work in the original executor and allocation domain.
    pub execution: RuntimeContext,
    /// Prepare native network control through the application's selected owner.
    pub network_starter: Arc<dyn NetworkStarter>,
    /// Retain the quota journal installed by this process.
    pub quota_changes: QuotaChanges,
}

/// Installed user and role projections used by management.
pub struct WebIdentity {
    /// Use the installed identity authority.
    pub authentication: Arc<dyn AuthenticationAuthority>,
    /// Read roles from the installed repository.
    pub role_reader: Arc<dyn RoleReader>,
    /// Observe user profiles through the same installed identity store.
    pub user_profile_reader: Arc<dyn UserProfileReader>,
    /// Check role codes through the already installed repository before a role write.
    pub role_code_conflicts: Arc<dyn RoleCodeConflicts>,
}

/// Installed driver catalogue, templates, and registration.
pub struct WebSouthward {
    /// Drive the installed southward catalogue.
    pub driver_commands: Arc<dyn DriverRuntimeCmd>,
    /// Observe connections on the original southward runtime.
    pub southward: Arc<dyn SouthwardManager>,
    /// Read persisted driver schemas from the original installed repository.
    pub driver_template_reader: Arc<dyn DriverTemplateReader>,
    /// Driver management projections from the same installed catalogue.
    pub driver_reader: Arc<dyn DriverReader>,
    /// Persist driver records through the same installed catalogue.
    pub driver_registrations: Arc<dyn DriverRegistrationStore>,
}

/// Installed channel, device, point, and action observations.
pub struct WebConfiguration {
    /// Apply channel changes through the original coordinator.
    pub channel_commands: Arc<dyn ChannelRuntimeCmd>,
    /// Apply device changes through the original coordinator.
    pub device_commands: Arc<dyn DeviceRuntimeCmd>,
    /// Apply point changes through the original coordinator.
    pub point_commands: Arc<dyn PointRuntimeCmd>,
    /// Apply action changes through the original coordinator.
    pub action_commands: Arc<dyn ActionRuntimeCmd>,
    /// Refer to the installed engineering service.
    pub engineering: Arc<dyn Engineering>,
    /// Publish through the original engineering authority.
    pub engineering_publication: Arc<dyn EngineeringPublication>,
    /// Observe actions from the already installed repository.
    pub action_reader: Arc<dyn ActionReader>,
    /// Check configuration keys before publishing a mutation.
    pub configuration_conflicts: Arc<dyn ConfigurationConflicts>,
    /// Read configured topology through the installed physical pool.
    pub topology_reader: Arc<dyn TopologyReader>,
}

/// Installed control authority and operation history.
pub struct WebControl {
    /// Execute control work through its original owner.
    pub control_operations: Arc<dyn ControlOperations>,
    /// Read control authority and route records from this installation.
    pub control_binding_reader: Arc<dyn ControlBindingReader>,
    /// Retained operation discovery for authenticated management requests.
    pub control_history_reader: Arc<dyn ControlHistoryReader>,
}

/// The original quota alarm repository ports.
pub struct WebAlarm {
    /// Read quota alarm history through the same installed repository.
    pub quota_alarm_reader: Arc<dyn QuotaAlarmReader>,
    /// Write quota alarms through the original installed repository.
    pub quota_alarm_writer: Arc<dyn QuotaAlarmWriter>,
}

/// Installed application and plugin services.
pub struct WebNorthward {
    /// Change applications through their original runtime owner.
    pub app_commands: Arc<dyn AppRuntimeCmd>,
    /// Change native plugins through their installed runtime owner.
    pub plugin_commands: Arc<dyn PluginRuntimeCmd>,
    /// Change subscriptions through their original owner.
    pub app_subscriptions: Arc<dyn AppSubRuntimeCmd>,
    /// Observe the original northward runtime.
    pub northward: Arc<dyn NorthwardManager>,
    /// Read subscriptions from the already installed repository.
    pub app_sub_reader: Arc<dyn AppSubReader>,
    /// Read the installed application catalogue through the original pool.
    pub app_reader: Arc<dyn AppReader>,
    /// Read application references through the exact installed repository.
    pub app_reference_reader: Arc<dyn AppReferenceReader>,
    /// Read complete plugin records from this installation.
    pub plugin_reader: Arc<dyn PluginReader>,
    /// Read persisted plugin identity and metadata from the same installation.
    pub plugin_artifacts: Arc<dyn PluginArtifactReader>,
    /// Persist registrations through the same catalogue.
    pub plugin_registrations: Arc<dyn PluginRegistrationStore>,
    /// Read app queue policy and receipts from the original installed repository.
    pub app_queue_reader: Arc<dyn AppQueueReader>,
}

/// Branding, menus, and host scoped logging.
pub struct WebManagement {
    /// Observe installed capability owners.
    pub capabilities: Arc<dyn Capabilities>,
    /// Use the installed read-only metrics source.
    pub metrics: Arc<dyn MetricsSource>,
    /// Observe installed latest-state and delta monitoring views.
    pub runtime_observation: Arc<dyn RuntimeObservationPort>,
    /// Read and publish policies on the installed quota owners.
    pub runtime_quotas: Arc<dyn RuntimeQuotas>,
    /// Use the log controller already installed by the original process.
    pub scoped_logging: Arc<dyn ScopedLogging>,
    /// Resolve log targets using the same store already installed by the process.
    pub scoped_log_targets: Arc<dyn ScopedLogTargets>,
    /// Borrow public branding from the already installed repository.
    pub branding_reader: Arc<dyn BrandingReader>,
    /// Read menu rows from the installed repository.
    pub menu_reader: Arc<dyn MenuReader>,
}

/// Confirmation concerns database users, independently of historical work errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DatabaseUse {
    /// Real listener/request and stream owners cannot access the database again.
    Retired,
    /// A real database user has not confirmed retirement.
    Unconfirmed,
}

/// Cleanup can preserve a prior error after its database users have truly exited.
pub struct RetirementReport {
    /// Original component failure remains a failure on every repeated wait.
    pub result: NGResult<()>,
    /// This witness never follows merely from an error or a cancellation request.
    pub database_use: DatabaseUse,
}

impl From<NGResult<()>> for RetirementReport {
    fn from(result: NGResult<()>) -> Self {
        let database_use = if result.is_ok() {
            DatabaseUse::Retired
        } else {
            DatabaseUse::Unconfirmed
        };
        Self {
            result,
            database_use,
        }
    }
}
