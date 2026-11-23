//! Closed adapters derived from the canonical HTTP DTO declarations.

use super::{Decode, Failure, Fixed, Scope};

use ng_gateway_models::domain::resource_quota::{
    app_configuration::AppConfigurationQuotaPatch,
    auth_admission::AuthAdmissionQuotaPatch,
    authorization_policy::AuthorizationPolicyQuotaPatch,
    capability_admission::CapabilityAdmissionQuotaPatch,
    control_admission::ControlAdmissionQuotaPatch,
    engineering_admission::EngineeringAdmissionQuotaPatch,
    engineering_assets::EngineeringAssetQuotaPatch,
    engineering_browse::EngineeringBrowseQuotaPatch,
    engineering_comparison::EngineeringComparisonQuotaPatch,
    engineering_mapping::EngineeringMappingQuotaPatch,
    engineering_publication::EngineeringPublicationQuotaPatch,
    engineering_source::EngineeringSourceQuotaPatch,
    engineering_validator::EngineeringValidatorQuotaPatch,
    ethernet_capture::EthernetCaptureQuotaPatch,
    login_admission::LoginAdmissionQuotaPatch,
    native_libraries::NativeLibraryQuotaPatch,
    northward_events::NorthwardEventsQuotaPatch,
    northward_queue::NorthwardEventQueueQuotaPatch,
    session_admission::SessionAdmissionQuotaPatch,
    southward_configuration::SouthwardConfigurationQuotaPatch,
    southward_materials::SouthwardMaterialQuotaPatch,
    southward_retained_state::SouthwardRetainedStateQuotaPatch,
    web_http_ingress::HttpIngressQuotaPatch,
    web_template_transport::WebTemplateTransportQuotaPatch,
    web_template_workbook::WebTemplateWorkbookQuotaPatch,
    web_tls::{WebTlsPemQuotaPatch, WebTlsWorkQuotaPatch},
    web_ui_preparation::WebUiPreparationQuotaPatch,
    web_ui_response::WebUiResponseQuotaPatch,
    websocket_admission::WebSocketAdmissionQuotaPatch,
    websocket_traffic::WebSocketTrafficQuotaPatch,
    ExtensionStoreQuotaPatch, QuotaChangeRequest, QuotaEdit,
};

use serde::{de::Error as _, Deserializer};

impl Fixed for [u8; 6] {}

impl Fixed for bool {}

impl Fixed for char {}

impl Fixed for f32 {}

impl Fixed for f64 {}

impl Fixed for i128 {}

impl Fixed for i16 {}

impl Fixed for i32 {}

impl Fixed for i64 {}

impl Fixed for i8 {}

impl Fixed for isize {}

impl Fixed for std::net::IpAddr {}

impl Fixed for u128 {}

impl Fixed for u16 {}

impl Fixed for u32 {}

impl Fixed for u64 {}

impl Fixed for u8 {}

impl Fixed for usize {}

impl Fixed for uuid::Uuid {}

impl Fixed for chrono::DateTime<chrono::Utc> {}

impl Fixed for ng_gateway_models::domain::channel::ChangeChannelStatus {}

impl Fixed for ng_gateway_models::domain::common::ClearByChannelPayload {}

impl Fixed for ng_gateway_models::domain::common::ClearByDevicePayload {}

impl Fixed for ng_gateway_models::domain::device::ChangeDeviceStatus {}

impl Fixed for ng_gateway_models::domain::engineering::ComparisonStatus {}

impl Fixed for ng_gateway_models::domain::engineering::ReportPointMapping {}

impl Fixed for ng_gateway_models::domain::engineering::SelectionClass {}

impl Fixed for ng_gateway_models::domain::engineering_goose_publication::TrafficDomain {}

impl Fixed for ng_gateway_models::domain::net_debug::HttpMethod {}

impl Fixed for ng_gateway_models::domain::net_debug::PingMode {}

impl Fixed for ng_gateway_models::domain::resource_alarm::QuotaAlarmRuleEdit {}

impl Fixed for ng_gateway_models::domain::resource_quota::QuotaAmount {}

impl Fixed for ng_gateway_models::domain::role::ChangeRoleStatus {}

impl Fixed for ng_gateway_models::domain::system_settings::CleanupLogFilesRequest {}

impl Fixed for ng_gateway_models::domain::system_settings::LogLevel {}

impl Fixed for ng_gateway_models::domain::system_settings::LoggingOutputFormat {}

impl Fixed for ng_gateway_models::domain::system_settings::LoggingRotationMode {}

impl Fixed for ng_gateway_models::domain::system_settings::LoggingTimeRotation {}

impl Fixed for ng_gateway_models::domain::system_settings::PatchCollectorSettingsRequest {}

impl Fixed for ng_gateway_models::domain::system_settings::PatchLoggingCleanupSettingsRequest {}

impl Fixed for ng_gateway_models::domain::system_settings::PatchLoggingControlSettingsRequest {}

impl Fixed for ng_gateway_models::domain::system_settings::PatchLoggingFileRetentionRequest {}

impl Fixed for ng_gateway_models::domain::system_settings::PatchLoggingFileRotationRequest {}

impl Fixed for ng_gateway_models::domain::system_settings::PatchNorthwardSettingsRequest {}

impl Fixed for ng_gateway_models::domain::system_settings::PatchRetryPolicyRequest {}

impl Fixed for ng_gateway_models::domain::system_settings::PatchSouthwardSettingsRequest {}

impl Fixed for ng_gateway_models::domain::system_settings::SetAppLogLevelRequest {}

impl Fixed for ng_gateway_models::domain::system_settings::SetChannelLogLevelRequest {}

impl Fixed for ng_gateway_models::domain::system_settings::SetGlobalLogLevelRequest {}

impl Fixed for ng_gateway_models::domain::user::ChangeUserStatus {}

impl Fixed for ng_gateway_models::enums::common::AccessMode {}

impl Fixed for ng_gateway_models::enums::common::CollectionType {}

impl Fixed for ng_gateway_models::enums::common::DataPointType {}

impl Fixed for ng_gateway_models::enums::common::DataType {}

impl Fixed for ng_gateway_models::enums::common::ReportType {}

impl Fixed for ng_gateway_models::enums::common::Status {}

impl Fixed for ng_gateway_models::enums::role::RoleType {}

impl Fixed for ng_gateway_sdk::control_binding::PhysicalAuthorityId {}

impl Fixed for ng_gateway_sdk::engineering::declarations::DocumentRole {}

impl Fixed for ng_gateway_sdk::engineering::declarations::Edition {}

impl Fixed for ng_gateway_sdk::engineering::declarations::StandardPart {}

impl Fixed for ng_gateway_sdk::engineering::declarations::SupportDeclaration {}

impl Fixed for ng_gateway_sdk::engineering::namespaces::MappingPrimitive {}

impl Fixed for ng_gateway_sdk::engineering::namespaces::NamespaceRules {}

impl Fixed for ng_gateway_sdk::engineering::namespaces::PresenceRules {}

impl Fixed for ng_gateway_sdk::northward::model::QueuePolicy {}

impl Fixed for ng_gateway_sdk::northward::types::DropPolicy {}

impl Fixed for ng_gateway_sdk::retry::RetryPolicy {}

impl Fixed for ng_gateway_sdk::southward::model::ConnectionPolicy {}

impl Fixed for crate::streams::Endpoint {}

decode_json_object!(ng_gateway_models::domain::resource_alarm::QuotaAlarmAction, true, {
    F0 / acknowledge: bool => "acknowledge", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / silence_until: Option<chrono::DateTime<chrono::Utc>> => "silenceUntil", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / reason: String => "reason", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Fixed for ng_gateway_models::domain::resource_quota::northward_app_queue::AppQueueQuotaPatch {}

decode_json_object!(ng_gateway_models::domain::resource_quota::northward_app_queue::AppQueueQuotaEdit, true, {
    F0 / expected_revision: ng_gateway_models::domain::resource_quota::QuotaAmount => "expectedRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / patch: ng_gateway_models::domain::resource_quota::northward_app_queue::AppQueueQuotaPatch => "patch", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::resource_quota::northward_app_queue::AppQueueQuotaChangeRequest, true, {
    F0 / request_id: uuid::Uuid => "requestId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / edit: ng_gateway_models::domain::resource_quota::northward_app_queue::AppQueueQuotaEdit => "edit", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

// The file CAS, runtime CAS and idempotency envelope are identical across all typed policies.
macro_rules! quota_payloads {
    ($patch:ty, $edit:ident, $change:ident) => {
        impl Fixed for $patch {}
        type $edit = QuotaEdit<$patch>;
        type $change = QuotaChangeRequest<$patch>;

        decode_json_object!($edit, true, {
            F0 / expected_source_hash: Option<String> => "expectedSourceHash", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
            F1 / expected_owner_id: uuid::Uuid => "expectedOwnerId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
            F2 / expected_policy_revision: ng_gateway_models::domain::resource_quota::QuotaAmount => "expectedPolicyRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
            F3 / patch: $patch => "patch", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
        });

        decode_json_object!($change, true, {
            F0 / request_id: uuid::Uuid => "requestId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
            F1 / edit: $edit => "edit", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
        });
    };
}

quota_payloads!(
    ExtensionStoreQuotaPatch,
    ExtensionStoreQuotaEdit,
    ExtensionStoreQuotaChange
);
quota_payloads!(
    NorthwardEventsQuotaPatch,
    NorthwardEventsQuotaEdit,
    NorthwardEventsQuotaChange
);
quota_payloads!(
    NorthwardEventQueueQuotaPatch,
    NorthwardEventQueueQuotaEdit,
    NorthwardEventQueueQuotaChange
);
quota_payloads!(
    AppConfigurationQuotaPatch,
    AppConfigurationQuotaEdit,
    AppConfigurationQuotaChange
);
quota_payloads!(
    SouthwardRetainedStateQuotaPatch,
    SouthwardRetainedStateQuotaEdit,
    SouthwardRetainedStateQuotaChange
);
quota_payloads!(
    SouthwardConfigurationQuotaPatch,
    SouthwardConfigurationQuotaEdit,
    SouthwardConfigurationQuotaChange
);
quota_payloads!(
    SouthwardMaterialQuotaPatch,
    SouthwardMaterialQuotaEdit,
    SouthwardMaterialQuotaChange
);
quota_payloads!(
    EthernetCaptureQuotaPatch,
    EthernetCaptureQuotaEdit,
    EthernetCaptureQuotaChange
);
quota_payloads!(
    ControlAdmissionQuotaPatch,
    ControlAdmissionQuotaEdit,
    ControlAdmissionQuotaChange
);
quota_payloads!(
    NativeLibraryQuotaPatch,
    NativeLibraryQuotaEdit,
    NativeLibraryQuotaChange
);

quota_payloads!(
    EngineeringAdmissionQuotaPatch,
    EngineeringAdmissionQuotaEdit,
    EngineeringAdmissionQuotaChange
);

quota_payloads!(
    EngineeringAssetQuotaPatch,
    EngineeringAssetQuotaEdit,
    EngineeringAssetQuotaChange
);

quota_payloads!(
    EngineeringBrowseQuotaPatch,
    EngineeringBrowseQuotaEdit,
    EngineeringBrowseQuotaChange
);

quota_payloads!(
    EngineeringComparisonQuotaPatch,
    EngineeringComparisonQuotaEdit,
    EngineeringComparisonQuotaChange
);

quota_payloads!(
    EngineeringMappingQuotaPatch,
    EngineeringMappingQuotaEdit,
    EngineeringMappingQuotaChange
);

quota_payloads!(
    EngineeringPublicationQuotaPatch,
    EngineeringPublicationQuotaEdit,
    EngineeringPublicationQuotaChange
);

quota_payloads!(
    EngineeringSourceQuotaPatch,
    EngineeringSourceQuotaEdit,
    EngineeringSourceQuotaChange
);

quota_payloads!(
    EngineeringValidatorQuotaPatch,
    EngineeringValidatorQuotaEdit,
    EngineeringValidatorQuotaChange
);

quota_payloads!(
    AuthAdmissionQuotaPatch,
    AuthAdmissionQuotaEdit,
    AuthAdmissionQuotaChange
);

quota_payloads!(
    HttpIngressQuotaPatch,
    HttpIngressQuotaEdit,
    HttpIngressQuotaChange
);

quota_payloads!(
    LoginAdmissionQuotaPatch,
    LoginAdmissionQuotaEdit,
    LoginAdmissionQuotaChange
);

quota_payloads!(
    SessionAdmissionQuotaPatch,
    SessionAdmissionQuotaEdit,
    SessionAdmissionQuotaChange
);

quota_payloads!(
    AuthorizationPolicyQuotaPatch,
    AuthorizationPolicyQuotaEdit,
    AuthorizationPolicyQuotaChange
);

quota_payloads!(
    WebSocketAdmissionQuotaPatch,
    WebSocketAdmissionQuotaEdit,
    WebSocketAdmissionQuotaChange
);

quota_payloads!(
    WebSocketTrafficQuotaPatch,
    WebSocketTrafficQuotaEdit,
    WebSocketTrafficQuotaChange
);

quota_payloads!(
    WebUiPreparationQuotaPatch,
    WebUiPreparationQuotaEdit,
    WebUiPreparationQuotaChange
);

quota_payloads!(
    WebUiResponseQuotaPatch,
    WebUiResponseQuotaEdit,
    WebUiResponseQuotaChange
);

quota_payloads!(
    WebTlsPemQuotaPatch,
    WebTlsPemQuotaEdit,
    WebTlsPemQuotaChange
);

quota_payloads!(
    WebTlsWorkQuotaPatch,
    WebTlsWorkQuotaEdit,
    WebTlsWorkQuotaChange
);

quota_payloads!(
    WebTemplateTransportQuotaPatch,
    WebTemplateTransportQuotaEdit,
    WebTemplateTransportQuotaChange
);

quota_payloads!(
    WebTemplateWorkbookQuotaPatch,
    WebTemplateWorkbookQuotaEdit,
    WebTemplateWorkbookQuotaChange
);

quota_payloads!(
    CapabilityAdmissionQuotaPatch,
    CapabilityAdmissionQuotaEdit,
    CapabilityAdmissionQuotaChange
);

decode_json_object!(ng_gateway_models::authentication::RolePermission, true, {
    F0 / kind: String => "kind", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / resource: String => "resource", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / operation: String => "operation", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::action::NewAction, false, {
    F0 / device_id: i32 => "deviceId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / command: String => "command", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / inputs: ng_gateway_models::entities::action::Parameters => "inputs", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::action::UpdateAction, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / device_id: i32 => "deviceId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / command: String => "command", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / inputs: ng_gateway_models::entities::action::Parameters => "inputs", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::app::ChangeAppStatus, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / status: ng_gateway_models::enums::common::Status => "status", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / expected_revision: String => "expectedRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::app::NewApp, false, {
    F0 / plugin_id: i32 => "pluginId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / description: Option<String> => "description", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / config: serde_json::Value => "config", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / retry_policy: ng_gateway_sdk::retry::RetryPolicy => "retryPolicy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / queue_policy: ng_gateway_sdk::northward::model::QueuePolicy => "queuePolicy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::app::UpdateApp, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / description: Option<Option<String>> => "description", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / config: serde_json::Value => "config", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / retry_policy: ng_gateway_sdk::retry::RetryPolicy => "retryPolicy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / queue_policy: Option<ng_gateway_sdk::northward::model::QueuePolicy> => "queuePolicy", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / expected_revision: String => "expectedRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::app_sub::NewAppSub, false, {
    F0 / app_id: i32 => "appId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / all_devices: bool => "allDevices", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / device_ids: Option<ng_gateway_models::entities::app_sub::Ids> => "deviceIds", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / priority: i16 => "priority", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::app_sub::UpdateAppSub, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / all_devices: bool => "allDevices", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / device_ids: Option<Option<ng_gateway_models::entities::app_sub::Ids>> => "deviceIds", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / priority: i16 => "priority", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::auth::LoginRequest, true, {
    F0 / request_id: uuid::Uuid => "requestId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / username: Option<String> => "username", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / password: Option<String> => "password", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::branding::UpdateBrandingTitle, false, {
    F0 / title: String => "title", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::channel::NewChannel, false, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / driver_id: i32 => "driverId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / collection_type: ng_gateway_models::enums::common::CollectionType => "collectionType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / period: Option<u32> => "period", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / report_type: ng_gateway_models::enums::common::ReportType => "reportType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / connection_policy: ng_gateway_sdk::southward::model::ConnectionPolicy => "connectionPolicy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / driver_config: serde_json::Value => "driverConfig", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::channel::UpdateChannel, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / driver_id: i32 => "driverId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / collection_type: ng_gateway_models::enums::common::CollectionType => "collectionType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / period: Option<u32> => "period", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / report_type: ng_gateway_models::enums::common::ReportType => "reportType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / connection_policy: ng_gateway_sdk::southward::model::ConnectionPolicy => "connectionPolicy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / driver_config: serde_json::Value => "driverConfig", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::common::BatchDeletePayload, false, {
    F0 / ids: Vec<i32> => "ids", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::configuration::ActivateRequest, true, {
    F0 / expected_revision: ng_gateway_models::domain::configuration::ConfigurationRevision => "expectedRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_models::domain::configuration::ConfigurationRevision {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        scope.parsed(deserializer)
    }
    fn copy_value(&self, _: &mut Scope) -> Result<Self, Failure> {
        Ok(*self)
    }
}

decode_json_object!(ng_gateway_models::domain::control_request::CancelControlRequest, true, {
    F0 / idempotency_key: String => "idempotencyKey", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / expected_fingerprint: String => "expectedFingerprint", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / reason: String => "reason", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::control_request::CreateControlAuthority, true, {
    F0 / authority_id: ng_gateway_sdk::control_binding::PhysicalAuthorityId => "authorityId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / label: String => "label", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::control_request::ProposeControlRoute, true, {
    F0 / authority_id: ng_gateway_sdk::control_binding::PhysicalAuthorityId => "authorityId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / channel_id: i32 => "channelId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / expected_revision: Option<String> => "expectedRevision", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / route_snapshot: serde_json::Value => "routeSnapshot", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / reason: String => "reason", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::control_request::ReconcileControlRequest, true, {
    F0 / expected_fingerprint: String => "expectedFingerprint", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / reason: String => "reason", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / evidence: serde_json::Value => "evidence", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::control_request::VerifyControlAuthority, true, {
    F0 / expected_revision: String => "expectedRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / reason: String => "reason", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / evidence: serde_json::Value => "evidence", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::device::NewDevice, false, {
    F0 / channel_id: i32 => "channelId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / device_name: String => "deviceName", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / device_type: String => "deviceType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / driver_config: Option<serde_json::Value> => "driverConfig", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::device::UpdateDevice, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / channel_id: i32 => "channelId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / device_name: String => "deviceName", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / device_type: String => "deviceType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / status: ng_gateway_models::enums::common::Status => "status", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / driver_config: Option<Option<serde_json::Value>> => "driverConfig", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering::AssetSelection, true, {
    F0 / digest: ng_gateway_sdk::engineering::AssetDigest => "digest", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_models::domain::engineering::BrowseLocation {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = super::raw(deserializer)?;
        let selected = super::tag(
            raw,
            scope.depth,
            "kind",
            &[
                ("dataSets", 0),
                ("reportControls", 1),
                ("dataSetMembers", 2),
                ("accessPoints", 3),
                ("networkAddresses", 4),
                ("addressParameters", 5),
                ("logicalDevices", 6),
                ("logicalNodes", 7),
                ("data", 8),
                ("enumerationValues", 9),
            ],
        )
        .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::BrowseLocation, ng_gateway_models::domain::engineering::BrowseLocation::DataSets, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / logical_node: String => "logicalNode", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            1 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::BrowseLocation, ng_gateway_models::domain::engineering::BrowseLocation::ReportControls, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / logical_node: String => "logicalNode", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            2 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::BrowseLocation, ng_gateway_models::domain::engineering::BrowseLocation::DataSetMembers, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / logical_node: String => "logicalNode", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / data_set: String => "dataSet", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            3 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::BrowseLocation, ng_gateway_models::domain::engineering::BrowseLocation::AccessPoints, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            4 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::BrowseLocation, ng_gateway_models::domain::engineering::BrowseLocation::NetworkAddresses, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / access_point: String => "accessPoint", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            5 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::BrowseLocation, ng_gateway_models::domain::engineering::BrowseLocation::AddressParameters, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / access_point: String => "accessPoint", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / network: usize => "network", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            6 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::BrowseLocation, ng_gateway_models::domain::engineering::BrowseLocation::LogicalDevices, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            7 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::BrowseLocation, ng_gateway_models::domain::engineering::BrowseLocation::LogicalNodes, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            8 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::BrowseLocation, ng_gateway_models::domain::engineering::BrowseLocation::Data, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / logical_node: String => "logicalNode", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / path: Vec<ng_gateway_models::domain::engineering::NodeComponent> => "path", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            9 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::BrowseLocation, ng_gateway_models::domain::engineering::BrowseLocation::EnumerationValues, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / logical_node: String => "logicalNode", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / path: Vec<ng_gateway_models::domain::engineering::NodeComponent> => "path", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            _ => Err(serde::de::Error::custom("unknown JSON variant")),
        };
        scope.leave();
        let value =
            result.map_err(|_: serde_json::Error| D::Error::custom("invalid tagged JSON input"))?;
        parser
            .end()
            .map_err(|_| D::Error::custom("invalid tagged JSON input"))?;
        Ok(value)
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        match self {
            Self::DataSets {
                server,
                domain,
                logical_node,
            } => Ok(Self::DataSets {
                server: server.copy_value(scope)?,
                domain: domain.copy_value(scope)?,
                logical_node: logical_node.copy_value(scope)?,
            }),
            Self::ReportControls {
                server,
                domain,
                logical_node,
            } => Ok(Self::ReportControls {
                server: server.copy_value(scope)?,
                domain: domain.copy_value(scope)?,
                logical_node: logical_node.copy_value(scope)?,
            }),
            Self::DataSetMembers {
                server,
                domain,
                logical_node,
                data_set,
            } => Ok(Self::DataSetMembers {
                server: server.copy_value(scope)?,
                domain: domain.copy_value(scope)?,
                logical_node: logical_node.copy_value(scope)?,
                data_set: data_set.copy_value(scope)?,
            }),
            Self::AccessPoints { server } => Ok(Self::AccessPoints {
                server: server.copy_value(scope)?,
            }),
            Self::NetworkAddresses {
                server,
                access_point,
            } => Ok(Self::NetworkAddresses {
                server: server.copy_value(scope)?,
                access_point: access_point.copy_value(scope)?,
            }),
            Self::AddressParameters {
                server,
                access_point,
                network,
            } => Ok(Self::AddressParameters {
                server: server.copy_value(scope)?,
                access_point: access_point.copy_value(scope)?,
                network: network.copy_value(scope)?,
            }),
            Self::LogicalDevices { server } => Ok(Self::LogicalDevices {
                server: server.copy_value(scope)?,
            }),
            Self::LogicalNodes { server, domain } => Ok(Self::LogicalNodes {
                server: server.copy_value(scope)?,
                domain: domain.copy_value(scope)?,
            }),
            Self::Data {
                server,
                domain,
                logical_node,
                path,
            } => Ok(Self::Data {
                server: server.copy_value(scope)?,
                domain: domain.copy_value(scope)?,
                logical_node: logical_node.copy_value(scope)?,
                path: path.copy_value(scope)?,
            }),
            Self::EnumerationValues {
                server,
                domain,
                logical_node,
                path,
            } => Ok(Self::EnumerationValues {
                server: server.copy_value(scope)?,
                domain: domain.copy_value(scope)?,
                logical_node: logical_node.copy_value(scope)?,
                path: path.copy_value(scope)?,
            }),
        }
    }
}

decode_json_object!(ng_gateway_models::domain::engineering::BrowseRequest, true, {
    F0 / location: ng_gateway_models::domain::engineering::BrowseLocation => "location", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / offset: usize => "offset", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / limit: usize => "limit", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering::CaptureRequest, true, {
    F0 / channel_id: i32 => "channelId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / configuration_revision: ng_gateway_models::domain::configuration::ConfigurationRevision => "configurationRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / domains: Vec<String> => "domains", domains, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering::ComparisonRequest, true, {
    F0 / declaration: ng_gateway_models::domain::engineering::AssetSelection => "declaration", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / observation: ng_gateway_models::domain::engineering::AssetSelection => "observation", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / domains: Vec<String> => "domains", domains, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / statuses: Vec<ng_gateway_models::domain::engineering::ComparisonStatus> => "statuses", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / offset: usize => "offset", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / limit: usize => "limit", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering::ControlPolicy, true, {
    F0 / expected_control_model: u8 => "expectedControlModel", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / origin_category: u8 => "originCategory", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / origin_identifier_hex: String => "originIdentifierHex", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / synchronism_check: bool => "synchronismCheck", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / interlocking_check: bool => "interlockingCheck", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / test: bool => "test", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / sbo_class: Option<ng_gateway_models::domain::engineering::SelectionClass> => "sboClass", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / selection_timeout_ms: Option<u64> => "selectionTimeoutMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F8 / termination_timeout_ms: Option<u64> => "terminationTimeoutMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering::FieldTarget, true, {
    F0 / functional_constraint: Option<String> => "functionalConstraint", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / logical_node: String => "logicalNode", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / path: Vec<ng_gateway_models::domain::engineering::NodeComponent> => "path", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_models::domain::engineering::MappingPurpose {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = super::raw(deserializer)?;
        let selected = super::tag(
            raw,
            scope.depth,
            "kind",
            &[("read", 0), ("parameterWrite", 1), ("control", 2)],
        )
        .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::MappingPurpose, ng_gateway_models::domain::engineering::MappingPurpose::Read, true, Some("kind"), {     F0 / value: ng_gateway_models::domain::engineering::FieldTarget => "value", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / quality: Option<ng_gateway_models::domain::engineering::FieldTarget> => "quality", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / source_time: Option<ng_gateway_models::domain::engineering::FieldTarget> => "sourceTime", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            1 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::MappingPurpose, ng_gateway_models::domain::engineering::MappingPurpose::ParameterWrite, true, Some("kind"), {     F0 / target: ng_gateway_models::domain::engineering::FieldTarget => "target", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            2 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::MappingPurpose, ng_gateway_models::domain::engineering::MappingPurpose::Control, true, Some("kind"), {     F0 / target: ng_gateway_models::domain::engineering::FieldTarget => "target", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / policy: ng_gateway_models::domain::engineering::ControlPolicy => "policy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            _ => Err(serde::de::Error::custom("unknown JSON variant")),
        };
        scope.leave();
        let value =
            result.map_err(|_: serde_json::Error| D::Error::custom("invalid tagged JSON input"))?;
        parser
            .end()
            .map_err(|_| D::Error::custom("invalid tagged JSON input"))?;
        Ok(value)
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        match self {
            Self::Read {
                value,
                quality,
                source_time,
            } => Ok(Self::Read {
                value: value.copy_value(scope)?,
                quality: quality.copy_value(scope)?,
                source_time: source_time.copy_value(scope)?,
            }),
            Self::ParameterWrite { target } => Ok(Self::ParameterWrite {
                target: target.copy_value(scope)?,
            }),
            Self::Control { target, policy } => Ok(Self::Control {
                target: target.copy_value(scope)?,
                policy: policy.copy_value(scope)?,
            }),
        }
    }
}

decode_json_object!(ng_gateway_models::domain::engineering::MappingRequest, true, {
    F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / access_point: Option<String> => "accessPoint", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / points: Vec<ng_gateway_models::domain::engineering::PointMapping> => "points", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / reports: Vec<ng_gateway_models::domain::engineering::ReportMapping> => "reports", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering::NodeComponent, true, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / indices: Vec<u32> => "indices", indices, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering::PointMapping, true, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / key: String => "key", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / r#type: ng_gateway_models::enums::common::DataPointType => "type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / unit: Option<String> => "unit", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / purpose: ng_gateway_models::domain::engineering::MappingPurpose => "purpose", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering::ReportMapping, true, {
    F0 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / logical_node: String => "logicalNode", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / report_name: String => "reportName", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / report_id: String => "reportId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / reservation: ng_gateway_models::domain::engineering::ReportReservation => "reservation", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / points: Vec<ng_gateway_models::domain::engineering::ReportPointMapping> => "points", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_models::domain::engineering::ReportReservation {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = super::raw(deserializer)?;
        let selected = super::tag(
            raw,
            scope.depth,
            "kind",
            &[
                ("urUnreserved", 0),
                ("brTimed", 1),
                ("brImplicitNoReservationField", 2),
            ],
        )
        .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => <serde::de::IgnoredAny as serde::Deserialize>::deserialize(&mut parser)
                .map(|_| Self::UrUnreserved),
            1 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering::ReportReservation, ng_gateway_models::domain::engineering::ReportReservation::BrTimed, true, Some("kind"), {     F0 / seconds: i16 => "seconds", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            2 => <serde::de::IgnoredAny as serde::Deserialize>::deserialize(&mut parser)
                .map(|_| Self::BrImplicitNoReservationField),
            _ => Err(serde::de::Error::custom("unknown JSON variant")),
        };
        scope.leave();
        let value =
            result.map_err(|_: serde_json::Error| D::Error::custom("invalid tagged JSON input"))?;
        parser
            .end()
            .map_err(|_| D::Error::custom("invalid tagged JSON input"))?;
        Ok(value)
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        match self {
            Self::UrUnreserved => Ok(Self::UrUnreserved),
            Self::BrTimed { seconds } => Ok(Self::BrTimed {
                seconds: seconds.copy_value(scope)?,
            }),
            Self::BrImplicitNoReservationField => Ok(Self::BrImplicitNoReservationField),
        }
    }
}

decode_json_object!(ng_gateway_models::domain::engineering_goose::SourceRequest, true, {
    F0 / namespaces: ng_gateway_sdk::engineering::namespaces::NamespaceBasis => "namespaces", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / declaration: ng_gateway_models::domain::engineering::AssetSelection => "declaration", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / observation: ng_gateway_models::domain::engineering::AssetSelection => "observation", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / control: String => "control", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / access_point: String => "accessPoint", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / subnetwork: String => "subnetwork", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering_goose_publication::Device, true, {
    F0 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering_goose_publication::Field, true, {
    F0 / member_index: usize => "memberIndex", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / path: Vec<ng_gateway_models::domain::engineering_goose_publication::Step> => "path", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering_goose_publication::MappingRequest, true, {
    F0 / devices: Vec<ng_gateway_models::domain::engineering_goose_publication::Device> => "devices", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / sources: Vec<ng_gateway_models::domain::engineering_goose_publication::Source> => "sources", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / points: Vec<ng_gateway_models::domain::engineering_goose_publication::Point> => "points", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering_goose_publication::Point, true, {
    F0 / source_index: usize => "sourceIndex", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / key: String => "key", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / r#type: ng_gateway_models::enums::common::DataPointType => "type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / unit: Option<String> => "unit", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / value: ng_gateway_models::domain::engineering_goose_publication::Field => "value", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / quality: Option<ng_gateway_models::domain::engineering_goose_publication::Field> => "quality", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / source_time: Option<ng_gateway_models::domain::engineering_goose_publication::Field> => "sourceTime", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering_goose_publication::Source, true, {
    F0 / id: String => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / selection: ng_gateway_models::domain::engineering_goose::SourceRequest => "selection", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / publisher: [u8; 6] => "publisher", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / tag: ng_gateway_models::domain::engineering_goose_publication::Tag => "tag", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / traffic_domain: ng_gateway_models::domain::engineering_goose_publication::TrafficDomain => "trafficDomain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / tal_multiplier: u32 => "talMultiplier", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / expiry_offset_ms: u32 => "expiryOffsetMs", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / max_tal_ms: u32 => "maxTalMs", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F8 / recovery_confirmations: u8 => "recoveryConfirmations", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_models::domain::engineering_goose_publication::Step {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct Step<'a>(&'a mut Scope);
        impl<'de> serde::de::Visitor<'de> for Step<'_> {
            type Value = ng_gateway_models::domain::engineering_goose_publication::Step;
            fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                out.write_str("a source component or index")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                self.0
                    .string(value)
                    .map(ng_gateway_models::domain::engineering_goose_publication::Step::Component)
            }
            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                u32::try_from(value)
                    .map(ng_gateway_models::domain::engineering_goose_publication::Step::Index)
                    .map_err(|_| E::custom("invalid source index"))
            }
            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                u32::try_from(value)
                    .map(ng_gateway_models::domain::engineering_goose_publication::Step::Index)
                    .map_err(|_| E::custom("invalid source index"))
            }
        }
        deserializer.deserialize_any(Step(scope))
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        match self {
            Self::Component(value) => value.copy_value(scope).map(Self::Component),
            Self::Index(value) => Ok(Self::Index(*value)),
        }
    }
}

impl Decode for ng_gateway_models::domain::engineering_goose_publication::Tag {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = super::raw(deserializer)?;
        let selected = super::tag(raw, scope.depth, "kind", &[("untagged", 0), ("tagged", 1)])
            .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => <serde::de::IgnoredAny as serde::Deserialize>::deserialize(&mut parser)
                .map(|_| Self::Untagged),
            1 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering_goose_publication::Tag, ng_gateway_models::domain::engineering_goose_publication::Tag::Tagged, true, Some("kind"), {     F0 / identifier: u16 => "identifier", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / priority: u8 => "priority", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            _ => Err(serde::de::Error::custom("unknown JSON variant")),
        };
        scope.leave();
        let value =
            result.map_err(|_: serde_json::Error| D::Error::custom("invalid tagged JSON input"))?;
        parser
            .end()
            .map_err(|_| D::Error::custom("invalid tagged JSON input"))?;
        Ok(value)
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        match self {
            Self::Untagged => Ok(Self::Untagged),
            Self::Tagged {
                identifier,
                priority,
            } => Ok(Self::Tagged {
                identifier: identifier.copy_value(scope)?,
                priority: priority.copy_value(scope)?,
            }),
        }
    }
}

impl Decode for ng_gateway_models::domain::engineering_publication::PublicationAcquisition {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = super::raw(deserializer)?;
        let selected = super::tag(raw, scope.depth, "protocol", &[("mms", 0), ("goose", 1)])
            .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering_publication::PublicationAcquisition, ng_gateway_models::domain::engineering_publication::PublicationAcquisition::Mms, true, Some("protocol"), {     F0 / mapping: ng_gateway_models::domain::engineering::MappingRequest => "mapping", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / contract: Box<ng_gateway_sdk::engineering::declarations::IedContract> => "contract", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            1 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering_publication::PublicationAcquisition, ng_gateway_models::domain::engineering_publication::PublicationAcquisition::Goose, true, Some("protocol"), {     F0 / mapping: ng_gateway_models::domain::engineering_goose_publication::MappingRequest => "mapping", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            _ => Err(serde::de::Error::custom("unknown JSON variant")),
        };
        scope.leave();
        let value =
            result.map_err(|_: serde_json::Error| D::Error::custom("invalid tagged JSON input"))?;
        parser
            .end()
            .map_err(|_| D::Error::custom("invalid tagged JSON input"))?;
        Ok(value)
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        match self {
            Self::Mms { mapping, contract } => Ok(Self::Mms {
                mapping: mapping.copy_value(scope)?,
                contract: contract.copy_value(scope)?,
            }),
            Self::Goose { mapping } => Ok(Self::Goose {
                mapping: mapping.copy_value(scope)?,
            }),
        }
    }
}

decode_json_object!(ng_gateway_models::domain::engineering_publication::PublicationChannel, true, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / driver_id: i32 => "driverId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / status: ng_gateway_models::enums::common::Status => "status", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / period: Option<u32> => "period", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / report_type: ng_gateway_models::enums::common::ReportType => "reportType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / connection_policy: ng_gateway_sdk::southward::model::ConnectionPolicy => "connectionPolicy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / connection_config: serde_json::Value => "connectionConfig", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::engineering_publication::PublicationRequest, true, {
    F0 / target: ng_gateway_models::domain::engineering_publication::PublicationTarget => "target", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / channel: ng_gateway_models::domain::engineering_publication::PublicationChannel => "channel", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / acquisition: ng_gateway_models::domain::engineering_publication::PublicationAcquisition => "acquisition", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_models::domain::engineering_publication::PublicationTarget {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = super::raw(deserializer)?;
        let selected = super::tag(raw, scope.depth, "kind", &[("create", 0), ("replace", 1)])
            .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => <serde::de::IgnoredAny as serde::Deserialize>::deserialize(&mut parser)
                .map(|_| Self::Create),
            1 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::engineering_publication::PublicationTarget, ng_gateway_models::domain::engineering_publication::PublicationTarget::Replace, true, Some("kind"), {     F0 / channel_id: i32 => "channelId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / base_revision: ng_gateway_models::domain::configuration::ConfigurationRevision => "baseRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            _ => Err(serde::de::Error::custom("unknown JSON variant")),
        };
        scope.leave();
        let value =
            result.map_err(|_: serde_json::Error| D::Error::custom("invalid tagged JSON input"))?;
        parser
            .end()
            .map_err(|_| D::Error::custom("invalid tagged JSON input"))?;
        Ok(value)
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        match self {
            Self::Create => Ok(Self::Create),
            Self::Replace {
                channel_id,
                base_revision,
            } => Ok(Self::Replace {
                channel_id: channel_id.copy_value(scope)?,
                base_revision: base_revision.copy_value(scope)?,
            }),
        }
    }
}

decode_json_object!(ng_gateway_models::domain::engineering_publication::PublishRequest, true, {
    F0 / proposal: ng_gateway_models::domain::engineering_publication::PublicationRequest => "proposal", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / preview_digest: ng_gateway_sdk::engineering::AssetDigest => "previewDigest", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::net_debug::HttpRequest, false, {
    F0 / method: ng_gateway_models::domain::net_debug::HttpMethod => "method", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / url: String => "url", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / headers: Option<Vec<(String, String)>> => "headers", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / body: Option<String> => "body", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / follow_redirects: Option<bool> => "followRedirects", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / insecure_tls: Option<bool> => "insecureTls", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / max_response_bytes: Option<usize> => "maxResponseBytes", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::net_debug::PingRequest, false, {
    F0 / host: String => "host", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / count: Option<u16> => "count", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / interval_ms: Option<u64> => "intervalMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / mode: Option<ng_gateway_models::domain::net_debug::PingMode> => "mode", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / tcp_port: Option<u16> => "tcpPort", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / payload_bytes: Option<usize> => "payloadBytes", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::net_debug::TcpConnectRequest, false, {
    F0 / host: String => "host", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / port: u16 => "port", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / read_banner: Option<bool> => "readBanner", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / banner_bytes: Option<usize> => "bannerBytes", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::network::ConfigureApRequest, false, {
    F0 / ssid: Option<String> => "ssid", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / password: Option<String> => "password", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / channel: Option<u32> => "channel", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / country_code: Option<String> => "countryCode", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / restart: Option<bool> => "restart", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::network::ConfigureInterfaceRequest, false, {
    F0 / ip_config: ng_gateway_models::domain::network::IpConfig => "ipConfig", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_models::domain::network::IpConfig {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = super::raw(deserializer)?;
        let selected = super::tag(
            raw,
            scope.depth,
            "method",
            &[("dhcp", 0), ("static", 1), ("disabled", 2)],
        )
        .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::network::IpConfig, ng_gateway_models::domain::network::IpConfig::Dhcp, false, Some("method"), {     F0 / dns: Option<Vec<std::net::IpAddr>> => "dns", plain, Default::default(), Default::default();
    F1 / search_domains: Option<Vec<String>> => "searchDomains", plain, Default::default(), Default::default(); }), 1 => decode_json_object_body!(scope, &mut parser, ng_gateway_models::domain::network::StaticIpConfig, ng_gateway_models::domain::network::StaticIpConfig,
                false, Some("method"), {     F0 / ip_address: std::net::IpAddr => "ipAddress", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / prefix_length: u8 => "prefixLength", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / gateway: Option<std::net::IpAddr> => "gateway", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / dns: Option<Vec<std::net::IpAddr>> => "dns", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / search_domains: Option<Vec<String>> => "searchDomains", plain, Default::default(), Default::default(); }).map(|value| Self::Static { config: value }), 2 => <serde::de::IgnoredAny as serde::Deserialize>::deserialize(&mut parser).map(|_| Self::Disabled),
            _ => Err(serde::de::Error::custom("unknown JSON variant")),
        };
        scope.leave();
        let value =
            result.map_err(|_: serde_json::Error| D::Error::custom("invalid tagged JSON input"))?;
        parser
            .end()
            .map_err(|_| D::Error::custom("invalid tagged JSON input"))?;
        Ok(value)
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        match self {
            Self::Dhcp {
                dns,
                search_domains,
            } => Ok(Self::Dhcp {
                dns: dns.copy_value(scope)?,
                search_domains: search_domains.copy_value(scope)?,
            }),
            Self::Static { config } => Ok(Self::Static {
                config: config.copy_value(scope)?,
            }),
            Self::Disabled => Ok(Self::Disabled),
        }
    }
}

decode_json_object!(ng_gateway_models::domain::network::StaticIpConfig, false, {
    F0 / ip_address: std::net::IpAddr => "ipAddress", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / prefix_length: u8 => "prefixLength", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / gateway: Option<std::net::IpAddr> => "gateway", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / dns: Option<Vec<std::net::IpAddr>> => "dns", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / search_domains: Option<Vec<String>> => "searchDomains", plain, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_models::domain::network::WifiConnectRequest, false, {
    F0 / ssid: String => "ssid", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / password: Option<String> => "password", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / bssid: Option<String> => "bssid", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / hidden: Option<bool> => "hidden", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / interface_name: Option<String> => "interfaceName", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / ip_config: Option<ng_gateway_models::domain::network::IpConfig> => "ipConfig", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::network::WifiDisconnectRequest, false, {
    F0 / interface_name: Option<String> => "interfaceName", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / disable_autoconnect: bool => "disableAutoconnect", plain, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_models::domain::point::NewPoint, false, {
    F0 / device_id: i32 => "deviceId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / key: String => "key", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / r#type: ng_gateway_models::enums::common::DataPointType => "type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / data_type: ng_gateway_models::enums::common::DataType => "dataType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / access_mode: ng_gateway_models::enums::common::AccessMode => "accessMode", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / unit: Option<String> => "unit", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / min_value: Option<f64> => "minValue", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F8 / max_value: Option<f64> => "maxValue", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F9 / transform_data_type: Option<ng_gateway_models::enums::common::DataType> => "transformDataType", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F10 / transform_scale: Option<f64> => "transformScale", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F11 / transform_offset: Option<f64> => "transformOffset", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F12 / transform_negate: bool => "transformNegate", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F13 / driver_config: serde_json::Value => "driverConfig", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::point::UpdatePoint, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / device_id: i32 => "deviceId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / key: String => "key", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / r#type: ng_gateway_models::enums::common::DataPointType => "type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / data_type: ng_gateway_models::enums::common::DataType => "dataType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / access_mode: ng_gateway_models::enums::common::AccessMode => "accessMode", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / unit: Option<Option<String>> => "unit", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F8 / min_value: Option<Option<f64>> => "minValue", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F9 / max_value: Option<Option<f64>> => "maxValue", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F10 / transform_data_type: Option<ng_gateway_models::enums::common::DataType> => "transformDataType", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F11 / transform_scale: Option<f64> => "transformScale", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F12 / transform_offset: Option<f64> => "transformOffset", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F13 / transform_negate: bool => "transformNegate", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F14 / driver_config: serde_json::Value => "driverConfig", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::point::WritePointPayload, true, {
    F0 / expected_channel_id: Option<i32> => "expectedChannelId", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / expected_device_id: Option<i32> => "expectedDeviceId", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / point_id: i32 => "pointId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / value: serde_json::Value => "value", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / idempotency_key: String => "idempotencyKey", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / expected_configuration_revision: Option<String> => "expectedConfigurationRevision", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::role::NewRole, false, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / code: String => "code", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / sort: Option<i32> => "sort", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / r#type: ng_gateway_models::enums::role::RoleType => "type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / additional_info: Option<serde_json::Value> => "additional_info", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::role::UpdateRole, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / code: String => "code", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / sort: Option<Option<i32>> => "sort", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / r#type: ng_gateway_models::enums::role::RoleType => "type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / additional_info: Option<Option<serde_json::Value>> => "additional_info", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::system_settings::DownloadLogFilesRequest, false, {
    F0 / files: Vec<String> => "files", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::system_settings::PatchLoggingFileOutputRequest, false, {
    F0 / enabled: Option<bool> => "enabled", plain, Default::default(), Default::default();
    F1 / dir: Option<String> => "dir", plain, Default::default(), Default::default();
    F2 / rotation: Option<ng_gateway_models::domain::system_settings::PatchLoggingFileRotationRequest> => "rotation", plain, Default::default(), Default::default();
    F3 / retention: Option<ng_gateway_models::domain::system_settings::PatchLoggingFileRetentionRequest> => "retention", plain, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_models::domain::system_settings::PatchLoggingOutputSettingsRequest, false, {
    F0 / format: Option<ng_gateway_models::domain::system_settings::LoggingOutputFormat> => "format", plain, Default::default(), Default::default();
    F1 / include_span_fields: Option<bool> => "includeSpanFields", plain, Default::default(), Default::default();
    F2 / file: Option<ng_gateway_models::domain::system_settings::PatchLoggingFileOutputRequest> => "file", plain, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_models::domain::user::NewUser, true, {
    F0 / username: String => "username", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / password: String => "password", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / nickname: String => "nickname", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / avatar: Option<String> => "avatar", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / phone: Option<String> => "phone", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / email: Option<String> => "email", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / additional_info: Option<serde_json::Value> => "additionalInfo", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_models::domain::user::ResetUserPassword, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / new_password: Option<String> => "newPassword", plain, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_models::domain::user::UpdateUser, true, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / nickname: String => "nickname", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / avatar: Option<Option<String>> => "avatar", present, Default::default(), Default::default();
    F3 / phone: Option<Option<String>> => "phone", present, Default::default(), Default::default();
    F4 / email: Option<Option<String>> => "email", present, Default::default(), Default::default();
    F5 / additional_info: Option<Option<serde_json::Value>> => "additionalInfo", present, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_models::entities::action::Parameter, false, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / key: String => "key", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / data_type: ng_gateway_models::enums::common::DataType => "dataType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / required: bool => "required", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / default_value: Option<serde_json::Value> => "defaultValue", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / max_value: Option<f64> => "maxValue", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / min_value: Option<f64> => "minValue", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / transform_data_type: Option<ng_gateway_models::enums::common::DataType> => "transformDataType", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F8 / transform_scale: Option<f64> => "transformScale", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F9 / transform_offset: Option<f64> => "transformOffset", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F10 / transform_negate: bool => "transformNegate", plain, Default::default(), Default::default();
    F11 / driver_config: serde_json::Value => "driverConfig", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_models::entities::action::Parameters {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        <Vec<ng_gateway_models::entities::action::Parameter>>::decode(scope, deserializer).map(Self)
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        Ok(Self(self.0.copy_value(scope)?))
    }
}

impl Decode for ng_gateway_models::entities::app_sub::Ids {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        <Vec<i32>>::decode(scope, deserializer).map(Self)
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        Ok(Self(self.0.copy_value(scope)?))
    }
}

impl Decode for ng_gateway_sdk::engineering::AssetDigest {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        scope.parsed(deserializer)
    }
    fn copy_value(&self, _: &mut Scope) -> Result<Self, Failure> {
        Ok(*self)
    }
}

decode_json_object!(ng_gateway_sdk::engineering::declarations::DocumentReference, true, {
    F0 / digest: ng_gateway_sdk::engineering::AssetDigest => "digest", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / roles: Vec<ng_gateway_sdk::engineering::declarations::DocumentRole> => "roles", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / label: String => "label", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / locator: Option<String> => "locator", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_sdk::engineering::declarations::IedContract, true, {
    F0 / manufacturer: Option<String> => "manufacturer", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / model: Option<String> => "model", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / firmware: Option<String> => "firmware", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / domains: Vec<String> => "domains", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / documents: Vec<ng_gateway_sdk::engineering::declarations::DocumentReference> => "documents", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / parts: Vec<ng_gateway_sdk::engineering::declarations::PartDeclaration> => "parts", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / substitution: Vec<ng_gateway_sdk::engineering::declarations::SubstitutionDeclaration> => "substitution", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_sdk::engineering::declarations::ObjectComponent, true, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / indices: Vec<u32> => "indices", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_sdk::engineering::declarations::ObjectScope, true, {
    F0 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / logical_node: String => "logicalNode", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / path: Vec<ng_gateway_sdk::engineering::declarations::ObjectComponent> => "path", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_sdk::engineering::declarations::PartDeclaration, true, {
    F0 / part: ng_gateway_sdk::engineering::declarations::StandardPart => "part", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / edition: ng_gateway_sdk::engineering::declarations::Edition => "edition", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / publication: String => "publication", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / sources: Vec<ng_gateway_sdk::engineering::AssetDigest> => "sources", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_sdk::engineering::declarations::SubstitutionDeclaration, true, {
    F0 / support: ng_gateway_sdk::engineering::declarations::SupportDeclaration => "support", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / source: ng_gateway_sdk::engineering::AssetDigest => "source", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / locator: String => "locator", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / objects: Vec<ng_gateway_sdk::engineering::declarations::ObjectScope> => "objects", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_sdk::engineering::namespaces::NamespaceBasis, true, {
    F0 / rules: ng_gateway_sdk::engineering::namespaces::NamespaceRules => "rules", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / presence_rules: ng_gateway_sdk::engineering::namespaces::PresenceRules => "presenceRules", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / data: Vec<ng_gateway_sdk::engineering::AssetDigest> => "data", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / services: Vec<ng_gateway_sdk::engineering::namespaces::NamespaceService> => "services", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_sdk::engineering::namespaces::NamespaceService, true, {
    F0 / service: ng_gateway_sdk::engineering::AssetDigest => "service", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / applicability: ng_gateway_sdk::engineering::AssetDigest => "applicability", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / data: ng_gateway_sdk::engineering::AssetDigest => "data", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / primitives: Vec<ng_gateway_sdk::engineering::namespaces::MappingPrimitive> => "primitives", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for Box<ng_gateway_sdk::engineering::declarations::IedContract> {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        scope.reserve::<D::Error>(
            std::alloc::Layout::new::<ng_gateway_sdk::engineering::declarations::IedContract>()
                .size(),
        )?;
        let value =
            ng_gateway_sdk::engineering::declarations::IedContract::decode(scope, deserializer)?;
        <Box<_> as fallible_collections::FallibleBox<_>>::try_new(value).map_err(|_| {
            scope.exhausted = true;
            D::Error::custom("admitted JSON Box allocation failed")
        })
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        scope.reserve::<Failure>(
            std::alloc::Layout::new::<ng_gateway_sdk::engineering::declarations::IedContract>()
                .size(),
        )?;
        let value = (**self).copy_value(scope)?;
        <Box<_> as fallible_collections::FallibleBox<_>>::try_new(value).map_err(|_| {
            scope.exhausted = true;
            Failure::Capacity
        })
    }
}
