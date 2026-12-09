//! Select the installed dependencies for gateway startup and Web workers.

use crate::application::process::AppProcess;
use ng_gateway_core::gateway::{persistence::GatewayPersistence, NGGateway};
use ng_gateway_domain::{
    lifecycle::{
        WebAlarm, WebConfiguration, WebControl, WebIdentity, WebInfrastructure, WebManagement,
        WebNorthward, WebSouthward, WebStartup,
    },
    ports::{
        builtin_artifacts::BuiltinArtifactStore, control_operations::ControlOperations,
        logging::ScopedLogging, metrics::MetricsSource, network::NetworkStarter,
        runtime_quotas::RuntimeQuotas,
    },
    ActionRuntimeCmd, AppRuntimeCmd, AppSubRuntimeCmd, ChannelRuntimeCmd, DeviceRuntimeCmd,
    DriverRuntimeCmd, PluginRuntimeCmd, PointRuntimeCmd,
};
use ng_gateway_repository::installation::SqliteRepository;
use std::sync::Arc;

pub(super) fn gateway_persistence(repository: &Arc<SqliteRepository>) -> GatewayPersistence {
    GatewayPersistence {
        authentication: repository.authentication_store(),
        engineering_assets: repository.engineering_asset_reader(),
        engineering_capture: repository.engineering_capture_store(),
        control_operations: repository.control_operations(),
        control_recovery: repository.control_recovery(),
        builtin_artifacts: Arc::clone(repository) as Arc<dyn BuiltinArtifactStore>,
        driver_artifacts: repository.driver_artifacts(),
        revocations: repository.revocation_store(),
        plugin_artifacts: repository.plugin_artifacts(),
        app_extensions: repository.app_extensions(),
        channel_activation: repository.channel_activation_store(),
        channel_restoration: repository.channel_restoration(),
        configuration_writer: repository.configuration_writer(),
        publication_writer: repository.publication_writer(),
        control_authority: repository.control_authority(),
        control_actions: repository.control_actions(),
        control_activation: repository.channel_activation(),
        app_configuration: repository.app_configuration_store(),
        app_deletion: repository.app_deletion(),
        app_queue: repository.app_queue_store(),
        app_subscriptions: repository.app_subscriptions(),
        driver_registrations: repository.driver_registrations(),
        quota_alarms: repository.quota_alarms(),
        quota_changes: repository.quota_changes(),
        control_history: repository.control_history(),
    }
}

pub(super) fn web_startup(
    process: &AppProcess,
    repository: &SqliteRepository,
    gateway: &Arc<NGGateway>,
    scoped_logging: Arc<dyn ScopedLogging>,
) -> WebStartup {
    WebStartup {
        infrastructure: WebInfrastructure {
            memory: process.memory().clone(),
            tasks: process.tasks().clone(),
            inspection: process.inspection(),
            readiness: process.readiness(),
            startup: process.start.clone(),
            execution: process.execution().clone(),
            network_starter: Arc::clone(gateway) as Arc<dyn NetworkStarter>,
            quota_changes: repository.quota_changes(),
        },
        identity: WebIdentity {
            authentication: gateway.authentication(),
            role_reader: repository.role_reader(),
            user_profile_reader: repository.user_profile_reader(),
            role_code_conflicts: repository.role_code_conflicts(),
        },
        southward: WebSouthward {
            driver_commands: Arc::clone(gateway) as Arc<dyn DriverRuntimeCmd>,
            southward: gateway.southward_manager(),
            driver_template_reader: repository.driver_template_reader(),
            driver_reader: repository.driver_reader(),
            driver_registrations: repository.driver_registrations(),
        },
        configuration: WebConfiguration {
            channel_commands: Arc::clone(gateway) as Arc<dyn ChannelRuntimeCmd>,
            device_commands: Arc::clone(gateway) as Arc<dyn DeviceRuntimeCmd>,
            point_commands: Arc::clone(gateway) as Arc<dyn PointRuntimeCmd>,
            action_commands: Arc::clone(gateway) as Arc<dyn ActionRuntimeCmd>,
            engineering: gateway.engineering(),
            engineering_publication: gateway.engineering_publication(),
            action_reader: repository.action_reader(),
            configuration_conflicts: repository.configuration_conflicts(),
            topology_reader: repository.topology_reader(),
        },
        control: WebControl {
            control_operations: Arc::clone(gateway) as Arc<dyn ControlOperations>,
            control_binding_reader: repository.control_binding_reader(),
            control_history_reader: repository.control_history_reader(),
        },
        alarm: WebAlarm {
            quota_alarm_reader: repository.quota_alarm_reader(),
            quota_alarm_writer: repository.quota_alarm_writer(),
        },
        northward: WebNorthward {
            app_commands: Arc::clone(gateway) as Arc<dyn AppRuntimeCmd>,
            plugin_commands: Arc::clone(gateway) as Arc<dyn PluginRuntimeCmd>,
            app_subscriptions: Arc::clone(gateway) as Arc<dyn AppSubRuntimeCmd>,
            northward: gateway.northward_manager(),
            app_sub_reader: repository.app_sub_reader(),
            app_reader: repository.app_reader(),
            app_reference_reader: repository.app_reference_reader(),
            plugin_reader: repository.plugin_reader(),
            plugin_artifacts: repository.plugin_artifacts(),
            plugin_registrations: repository.plugin_registrations(),
            app_queue_reader: repository.app_queue_reader(),
        },
        management: WebManagement {
            capabilities: gateway.capabilities(),
            metrics: Arc::clone(gateway) as Arc<dyn MetricsSource>,
            runtime_observation: gateway.runtime_observation(),
            runtime_quotas: Arc::clone(gateway) as Arc<dyn RuntimeQuotas>,
            scoped_logging,
            scoped_log_targets: repository.scoped_log_targets(),
            branding_reader: repository.branding_reader(),
            menu_reader: repository.menu_reader(),
        },
    }
}
