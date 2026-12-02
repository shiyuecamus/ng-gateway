//! Closed adapters derived from the canonical HTTP DTO declarations.

use super::{Decode, Failure, Fixed, Scope};

use ng_gateway_contracts::management::{
    connection::DecimalU64,
    engineering::{
        comparison::ComparisonStatusView,
        publication::{
            mapping::{goose, mms},
            request as publication,
        },
    },
    network::request::{
        ConfigureApRequest, ConfigureInterfaceRequest, IpConfigRequest, StaticIpRequest,
        WifiConnectRequest, WifiDisconnectRequest,
    },
};
use ng_gateway_domain::domain::resource_quota::{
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

use serde::{de::Error as _, Deserialize, Deserializer};
use serde_json::value::RawValue;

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

impl Fixed for ng_gateway_contracts::management::channel::ChannelPeriod {}

impl Fixed for ng_gateway_contracts::management::channel::ChannelConnectionPolicyRequest {}

impl Fixed for u128 {}

impl Fixed for u16 {}

impl Fixed for u32 {}

impl Fixed for u64 {}

impl Fixed for u8 {}

impl Fixed for usize {}

impl Fixed for uuid::Uuid {}

impl Fixed for chrono::DateTime<chrono::Utc> {}

impl Fixed for ng_gateway_domain::domain::channel::ChangeChannelStatus {}

impl Fixed for ng_gateway_domain::domain::common::ClearByChannelPayload {}

impl Fixed for ng_gateway_domain::domain::common::ClearByDevicePayload {}

impl Fixed for ng_gateway_domain::domain::device::ChangeDeviceStatus {}

impl Fixed for DecimalU64 {}

impl Fixed for mms::SelectionClass {}

impl Fixed for ng_gateway_domain::domain::engineering_goose_publication::TrafficDomain {}

impl Fixed for ng_gateway_domain::domain::net_debug::HttpMethod {}

impl Fixed for ng_gateway_domain::domain::net_debug::PingMode {}

impl Fixed for ng_gateway_domain::domain::resource_alarm::QuotaAlarmRuleEdit {}

impl Fixed for ng_gateway_domain::domain::resource_quota::QuotaAmount {}

impl Fixed for ng_gateway_domain::domain::role::ChangeRoleStatus {}

impl Fixed for ng_gateway_contracts::management::system_logs::SystemLogCleanupRequest {}

impl Fixed for ng_gateway_domain::domain::system_settings::LogLevel {}

impl Fixed for ng_gateway_domain::domain::system_settings::LoggingOutputFormat {}

impl Fixed for ng_gateway_domain::domain::system_settings::LoggingRotationMode {}

impl Fixed for ng_gateway_domain::domain::system_settings::LoggingTimeRotation {}

impl Fixed for ng_gateway_domain::domain::system_settings::PatchCollectorSettingsRequest {}

impl Fixed for ng_gateway_domain::domain::system_settings::PatchLoggingCleanupSettingsRequest {}

impl Fixed for ng_gateway_domain::domain::system_settings::PatchLoggingControlSettingsRequest {}

impl Fixed for ng_gateway_domain::domain::system_settings::PatchLoggingFileRetentionRequest {}

impl Fixed for ng_gateway_domain::domain::system_settings::PatchLoggingFileRotationRequest {}

impl Fixed for ng_gateway_domain::domain::system_settings::PatchNorthwardSettingsRequest {}

impl Fixed for ng_gateway_domain::domain::system_settings::PatchRetryPolicyRequest {}

impl Fixed for ng_gateway_domain::domain::system_settings::PatchSouthwardSettingsRequest {}

impl Fixed for ng_gateway_domain::domain::system_settings::SetAppLogLevelRequest {}

impl Fixed for ng_gateway_domain::domain::system_settings::SetChannelLogLevelRequest {}

impl Fixed for ng_gateway_domain::domain::system_settings::SetGlobalLogLevelRequest {}

impl Fixed for ng_gateway_domain::domain::user::ChangeUserStatus {}

impl Fixed for ng_gateway_domain::enums::common::AccessMode {}

impl Fixed for ng_gateway_domain::enums::common::CollectionType {}

impl Fixed for ng_gateway_domain::enums::common::DataPointType {}

impl Fixed for ng_gateway_domain::enums::common::DataType {}

impl Fixed for ng_gateway_models::value::data_type::DataType {}

impl Fixed for ng_gateway_domain::enums::common::ReportType {}

impl Fixed for ng_gateway_domain::enums::common::Status {}

impl Fixed for ng_gateway_domain::enums::role::RoleType {}

impl Fixed for ng_gateway_models::control::binding::PhysicalAuthorityId {}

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

impl Fixed for ng_gateway_contracts::management::identity::AuthTicketEndpoint {}

decode_json_object!(ng_gateway_domain::domain::resource_alarm::QuotaAlarmAction, true, {
    F0 / acknowledge: bool => "acknowledge", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / silence_until: Option<chrono::DateTime<chrono::Utc>> => "silenceUntil", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / reason: String => "reason", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

// These closed requests retain only fixed values. Use the same object-only Serde roots
// for actual HTTP and contract fixtures without creating a second spelling table.
impl Fixed for ng_gateway_contracts::management::app_queue::AppQueueEditRequest {}

impl Fixed for ng_gateway_contracts::management::app_queue::AppQueueChangeRequest {}

// The file CAS, runtime CAS and idempotency envelope are identical across all typed policies.
macro_rules! quota_payloads {
    ($patch:ty, $edit:ident, $change:ident) => {
        impl Fixed for $patch {}
        type $edit = QuotaEdit<$patch>;
        type $change = QuotaChangeRequest<$patch>;

        decode_json_object!($edit, true, {
            F0 / expected_source_hash: Option<String> => "expectedSourceHash", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
            F1 / expected_owner_id: uuid::Uuid => "expectedOwnerId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
            F2 / expected_policy_revision: ng_gateway_domain::domain::resource_quota::QuotaAmount => "expectedPolicyRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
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

decode_json_object!(ng_gateway_domain::authentication::RolePermission, true, {
    F0 / kind: String => "kind", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / resource: String => "resource", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / operation: String => "operation", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::action::NewAction, false, {
    F0 / device_id: i32 => "deviceId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / command: String => "command", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / inputs: ng_gateway_domain::domain::action::Parameters => "inputs", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::action::UpdateAction, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / device_id: i32 => "deviceId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / command: String => "command", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / inputs: ng_gateway_domain::domain::action::Parameters => "inputs", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::app::ChangeAppStatus, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / status: ng_gateway_domain::enums::common::Status => "status", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / expected_revision: String => "expectedRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::app::NewApp, false, {
    F0 / plugin_id: i32 => "pluginId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / description: Option<String> => "description", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / config: serde_json::Value => "config", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / retry_policy: ng_gateway_sdk::retry::RetryPolicy => "retryPolicy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / queue_policy: ng_gateway_sdk::northward::model::QueuePolicy => "queuePolicy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::app::UpdateApp, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / description: Option<Option<String>> => "description", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / config: serde_json::Value => "config", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / retry_policy: ng_gateway_sdk::retry::RetryPolicy => "retryPolicy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / queue_policy: Option<ng_gateway_sdk::northward::model::QueuePolicy> => "queuePolicy", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / expected_revision: String => "expectedRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::app_sub::NewAppSub, false, {
    F0 / app_id: i32 => "appId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / all_devices: bool => "allDevices", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / device_ids: Option<Vec<i32>> => "deviceIds", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / priority: i16 => "priority", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_contracts::management::app_sub::AppSubUpdateRequest, true, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / all_devices: ng_gateway_models::change::Patch<bool> => "all_devices", plain, Default::default(), Default::default();
    F2 / device_ids: ng_gateway_models::change::NullablePatch<Vec<i32>> => "device_ids", plain, Default::default(), Default::default();
    F3 / priority: ng_gateway_models::change::Patch<i16> => "priority", plain, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_contracts::management::identity::AuthLoginRequest, true, {
    F0 / request_id: uuid::Uuid => "requestId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / username: Option<String> => "username", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / password: Option<String> => "password", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_contracts::management::identity::AuthPasswordRequest, true, {
    F0 / old_password: String => "oldPassword", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / new_password: String => "newPassword", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});
decode_json_object!(ng_gateway_contracts::management::identity::AuthTicketRequest, true, {
    F0 / endpoint: ng_gateway_contracts::management::identity::AuthTicketEndpoint => "endpoint", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::branding::UpdateBrandingTitle, false, {
    F0 / title: String => "title", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::channel::NewChannel, false, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / driver_id: i32 => "driverId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / collection_type: ng_gateway_domain::enums::common::CollectionType => "collectionType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / period: Option<u32> => "period", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / report_type: ng_gateway_domain::enums::common::ReportType => "reportType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / connection_policy: ng_gateway_sdk::southward::model::ConnectionPolicy => "connectionPolicy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / driver_config: serde_json::Value => "driverConfig", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_contracts::management::channel::ChannelUpdateRequest, true, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / driver_id: i32 => "driver_id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / collection_type: i16 => "collection_type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / period: ng_gateway_contracts::management::channel::ChannelPeriod => "period", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / report_type: i16 => "report_type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / connection_policy: ng_gateway_contracts::management::channel::ChannelConnectionPolicyRequest => "connection_policy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / driver_config: serde_json::Value => "driver_config", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::common::BatchDeletePayload, false, {
    F0 / ids: Vec<i32> => "ids", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::configuration::ActivateRequest, true, {
    F0 / expected_revision: ng_gateway_domain::domain::configuration::ConfigurationRevision => "expectedRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_domain::domain::configuration::ConfigurationRevision {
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

decode_json_object!(ng_gateway_contracts::management::control::ControlCancelRequest, true, {
    F0 / idempotency_key: String => "idempotency_key", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / expected_fingerprint: String => "expected_fingerprint", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / reason: String => "reason", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::control_request::CreateControlAuthority, true, {
    F0 / authority_id: ng_gateway_models::control::binding::PhysicalAuthorityId => "authorityId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / label: String => "label", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::control_request::ProposeControlRoute, true, {
    F0 / authority_id: ng_gateway_models::control::binding::PhysicalAuthorityId => "authorityId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / channel_id: i32 => "channelId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / expected_revision: Option<String> => "expectedRevision", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / route_snapshot: serde_json::Value => "routeSnapshot", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / reason: String => "reason", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_contracts::management::control::ControlReconcileRequest, true, {
    F0 / expected_fingerprint: String => "expected_fingerprint", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / reason: String => "reason", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / evidence: serde_json::Value => "evidence", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::control_request::VerifyControlAuthority, true, {
    F0 / expected_revision: String => "expectedRevision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / reason: String => "reason", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / evidence: serde_json::Value => "evidence", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::device::NewDevice, false, {
    F0 / channel_id: i32 => "channelId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / device_name: String => "deviceName", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / device_type: String => "deviceType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / driver_config: Option<serde_json::Value> => "driverConfig", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_contracts::management::device::DeviceUpdateRequest, true, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / channel_id: i32 => "channel_id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / device_name: String => "device_name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / device_type: String => "device_type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / driver_config: ng_gateway_models::change::NullablePatch<serde_json::Value> => "driver_config", plain, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_domain::domain::engineering::AssetSelection, true, {
    F0 / digest: ng_gateway_sdk::engineering::AssetDigest => "digest", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

type BrowseInputLocation =
    ng_gateway_contracts::management::engineering::browse::location::BrowseLocation<
        String,
        Vec<ng_gateway_domain::domain::engineering::NodeComponent>,
    >;
type BrowseInput = ng_gateway_contracts::management::engineering::browse::location::BrowseRequest<
    BrowseInputLocation,
>;

impl Decode for BrowseInputLocation {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        let selected = super::tag(
            raw,
            scope.depth,
            "kind",
            &[
                ("data_sets", 0),
                ("report_controls", 1),
                ("data_set_members", 2),
                ("access_points", 3),
                ("network_addresses", 4),
                ("address_parameters", 5),
                ("logical_devices", 6),
                ("logical_nodes", 7),
                ("data", 8),
                ("enumeration_values", 9),
            ],
        )
        .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::DataSets, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / logical_node: String => "logical_node", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            1 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::ReportControls, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / logical_node: String => "logical_node", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            2 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::DataSetMembers, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / logical_node: String => "logical_node", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / data_set: String => "data_set", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            3 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::AccessPoints, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            4 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::NetworkAddresses, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / access_point: String => "access_point", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            5 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::AddressParameters, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / access_point: String => "access_point", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / network: usize => "network", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            6 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::LogicalDevices, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            7 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::LogicalNodes, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            8 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::Data, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / logical_node: String => "logical_node", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / path: Vec<ng_gateway_domain::domain::engineering::NodeComponent> => "path", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            9 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::EnumerationValues, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / logical_node: String => "logical_node", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / path: Vec<ng_gateway_domain::domain::engineering::NodeComponent> => "path", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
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

decode_json_object!(BrowseInput, true, {
    F0 / location: BrowseInputLocation => "location", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / offset: usize => "offset", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / limit: usize => "limit", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

type CaptureBody = ng_gateway_contracts::management::engineering::request::CaptureRequest<
    ng_gateway_domain::domain::configuration::ConfigurationRevision,
>;

decode_json_object!(CaptureBody, true, {
    F0 / channel_id: i32 => "channel_id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / configuration_revision: ng_gateway_domain::domain::configuration::ConfigurationRevision => "configuration_revision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / domains: Vec<String> => "domains", domains, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

type CompareSelection = ng_gateway_contracts::management::engineering::comparison::AssetSelection<
    ng_gateway_sdk::engineering::AssetDigest,
>;
type CompareInput = ng_gateway_contracts::management::engineering::comparison::ComparisonRequest<
    ng_gateway_sdk::engineering::AssetDigest,
    ng_gateway_domain::domain::engineering::ComparisonStatus,
>;

impl Decode for ng_gateway_domain::domain::engineering::ComparisonStatus {
    fn decode<'de, D: Deserializer<'de>>(_: &mut Scope, deserializer: D) -> Result<Self, D::Error> {
        Ok(match ComparisonStatusView::deserialize(deserializer)? {
            ComparisonStatusView::Agreement => Self::Agreement,
            ComparisonStatusView::Conflict => Self::Conflict,
            ComparisonStatusView::DeclaredOnly => Self::DeclaredOnly,
            ComparisonStatusView::ObservedOnly => Self::ObservedOnly,
            ComparisonStatusView::Unknown => Self::Unknown,
        })
    }

    fn copy_value(&self, _: &mut Scope) -> Result<Self, Failure> {
        Ok(*self)
    }
}

decode_json_object!(CompareSelection, true, {
    F0 / digest: ng_gateway_sdk::engineering::AssetDigest => "digest", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(CompareInput, true, {
    F0 / declaration: CompareSelection => "declaration", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / observation: CompareSelection => "observation", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / domains: Vec<String> => "domains", domains, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / statuses: Vec<ng_gateway_domain::domain::engineering::ComparisonStatus> => "statuses", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / offset: usize => "offset", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / limit: usize => "limit", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KindOnly {
    #[serde(rename = "kind")]
    _kind: serde::de::IgnoredAny,
}

type MmsMappingInput = mms::MappingRequest<
    ng_gateway_domain::domain::engineering::PointMapping,
    ng_gateway_domain::domain::engineering::ReportMapping,
>;

decode_json_object!(mms::ControlPolicy, true, {
    F0 / expected_control_model: u8 => "expected_control_model", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / origin_category: u8 => "origin_category", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / origin_identifier_hex: String => "origin_identifier_hex", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / synchronism_check: bool => "synchronism_check", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / interlocking_check: bool => "interlocking_check", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / test: bool => "test", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / sbo_class: Option<mms::SelectionClass> => "sbo_class", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / selection_timeout_ms: Option<DecimalU64> => "selection_timeout_ms", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F8 / termination_timeout_ms: Option<DecimalU64> => "termination_timeout_ms", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_domain::domain::engineering::ControlPolicy {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let wire = mms::ControlPolicy::decode(scope, deserializer)?;
        Ok(Self {
            expected_control_model: wire.expected_control_model,
            origin_category: wire.origin_category,
            origin_identifier_hex: wire.origin_identifier_hex,
            synchronism_check: wire.synchronism_check,
            interlocking_check: wire.interlocking_check,
            test: wire.test,
            sbo_class: wire.sbo_class.map(|value| match value {
                mms::SelectionClass::OperateOnce => {
                    ng_gateway_domain::domain::engineering::SelectionClass::OperateOnce
                }
                mms::SelectionClass::OperateMany => {
                    ng_gateway_domain::domain::engineering::SelectionClass::OperateMany
                }
            }),
            selection_timeout_ms: wire.selection_timeout_ms.map(|value| value.0),
            termination_timeout_ms: wire.termination_timeout_ms.map(|value| value.0),
        })
    }

    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        Ok(Self {
            expected_control_model: self.expected_control_model,
            origin_category: self.origin_category,
            origin_identifier_hex: self.origin_identifier_hex.copy_value(scope)?,
            synchronism_check: self.synchronism_check,
            interlocking_check: self.interlocking_check,
            test: self.test,
            sbo_class: self.sbo_class,
            selection_timeout_ms: self.selection_timeout_ms,
            termination_timeout_ms: self.termination_timeout_ms,
        })
    }
}

impl Decode for ng_gateway_domain::domain::engineering::ReportPointMapping {
    fn decode<'de, D: Deserializer<'de>>(_: &mut Scope, deserializer: D) -> Result<Self, D::Error> {
        let value = mms::ReportPointMapping::deserialize(deserializer)?;
        Ok(Self {
            point_index: value.point_index,
            value_member: value.value_member,
            quality_member: value.quality_member,
            time_member: value.time_member,
        })
    }

    fn copy_value(&self, _: &mut Scope) -> Result<Self, Failure> {
        Ok(self.clone())
    }
}

decode_json_object!(ng_gateway_domain::domain::engineering::FieldTarget, true, {
    F0 / functional_constraint: Option<String> => "functional_constraint", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / logical_node: String => "logical_node", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / path: Vec<ng_gateway_domain::domain::engineering::NodeComponent> => "path", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_domain::domain::engineering::MappingPurpose {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        let selected = super::tag(
            raw,
            scope.depth,
            "kind",
            &[("read", 0), ("parameter_write", 1), ("control", 2)],
        )
        .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_domain::domain::engineering::MappingPurpose, ng_gateway_domain::domain::engineering::MappingPurpose::Read, true, Some("kind"), {     F0 / value: ng_gateway_domain::domain::engineering::FieldTarget => "value", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / quality: Option<ng_gateway_domain::domain::engineering::FieldTarget> => "quality", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / source_time: Option<ng_gateway_domain::domain::engineering::FieldTarget> => "source_time", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            1 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_domain::domain::engineering::MappingPurpose, ng_gateway_domain::domain::engineering::MappingPurpose::ParameterWrite, true, Some("kind"), {     F0 / target: ng_gateway_domain::domain::engineering::FieldTarget => "target", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            2 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_domain::domain::engineering::MappingPurpose, ng_gateway_domain::domain::engineering::MappingPurpose::Control, true, Some("kind"), {     F0 / target: ng_gateway_domain::domain::engineering::FieldTarget => "target", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / policy: ng_gateway_domain::domain::engineering::ControlPolicy => "policy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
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

decode_json_object!(MmsMappingInput, true, {
    F0 / server: usize => "server", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / access_point: Option<String> => "access_point", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / points: Vec<ng_gateway_domain::domain::engineering::PointMapping> => "points", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / reports: Vec<ng_gateway_domain::domain::engineering::ReportMapping> => "reports", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::engineering::NodeComponent, true, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / indices: Vec<u32> => "indices", indices, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::engineering::PointMapping, true, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / key: String => "key", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / r#type: ng_gateway_domain::enums::common::DataPointType => "type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / unit: Option<String> => "unit", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / purpose: ng_gateway_domain::domain::engineering::MappingPurpose => "purpose", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::engineering::ReportMapping, true, {
    F0 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / logical_node: String => "logical_node", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / report_name: String => "report_name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / report_id: String => "report_id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / reservation: ng_gateway_domain::domain::engineering::ReportReservation => "reservation", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / points: Vec<ng_gateway_domain::domain::engineering::ReportPointMapping> => "points", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_domain::domain::engineering::ReportReservation {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        let selected = super::tag(
            raw,
            scope.depth,
            "kind",
            &[
                ("ur_unreserved", 0),
                ("br_timed", 1),
                ("br_implicit_no_reservation_field", 2),
            ],
        )
        .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => KindOnly::deserialize(&mut parser).map(|_| Self::UrUnreserved),
            1 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_domain::domain::engineering::ReportReservation, ng_gateway_domain::domain::engineering::ReportReservation::BrTimed, true, Some("kind"), {     F0 / seconds: i16 => "seconds", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            2 => KindOnly::deserialize(&mut parser).map(|_| Self::BrImplicitNoReservationField),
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

decode_json_object!(ng_gateway_domain::domain::engineering_goose::SourceRequest, true, {
    F0 / namespaces: ng_gateway_sdk::engineering::namespaces::NamespaceBasis => "namespaces", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / declaration: ng_gateway_domain::domain::engineering::AssetSelection => "declaration", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / observation: ng_gateway_domain::domain::engineering::AssetSelection => "observation", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / control: String => "control", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / access_point: String => "accessPoint", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / subnetwork: String => "subnetwork", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

type GooseMappingInput = goose::MappingRequest<
    ng_gateway_domain::domain::engineering_goose_publication::Device,
    ng_gateway_domain::domain::engineering_goose_publication::Source,
    ng_gateway_domain::domain::engineering_goose_publication::Point,
>;

decode_json_object!(ng_gateway_domain::domain::engineering_goose_publication::Device, true, {
    F0 / domain: String => "domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::engineering_goose_publication::Field, true, {
    F0 / member_index: usize => "member_index", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / path: Vec<ng_gateway_domain::domain::engineering_goose_publication::Step> => "path", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(GooseMappingInput, true, {
    F0 / devices: Vec<ng_gateway_domain::domain::engineering_goose_publication::Device> => "devices", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / sources: Vec<ng_gateway_domain::domain::engineering_goose_publication::Source> => "sources", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / points: Vec<ng_gateway_domain::domain::engineering_goose_publication::Point> => "points", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::engineering_goose_publication::Point, true, {
    F0 / source_index: usize => "source_index", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / key: String => "key", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / r#type: ng_gateway_domain::enums::common::DataPointType => "type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / unit: Option<String> => "unit", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / value: ng_gateway_domain::domain::engineering_goose_publication::Field => "value", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / quality: Option<ng_gateway_domain::domain::engineering_goose_publication::Field> => "quality", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / source_time: Option<ng_gateway_domain::domain::engineering_goose_publication::Field> => "source_time", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::engineering_goose_publication::Source, true, {
    F0 / id: String => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / selection: ng_gateway_domain::domain::engineering_goose::SourceRequest => "selection", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / publisher: [u8; 6] => "publisher", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / tag: ng_gateway_domain::domain::engineering_goose_publication::Tag => "tag", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / traffic_domain: ng_gateway_domain::domain::engineering_goose_publication::TrafficDomain => "traffic_domain", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / tal_multiplier: u32 => "tal_multiplier", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / expiry_offset_ms: u32 => "expiry_offset_ms", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / max_tal_ms: u32 => "max_tal_ms", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F8 / recovery_confirmations: u8 => "recovery_confirmations", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_domain::domain::engineering_goose_publication::Step {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct Step<'a>(&'a mut Scope);
        impl<'de> serde::de::Visitor<'de> for Step<'_> {
            type Value = ng_gateway_domain::domain::engineering_goose_publication::Step;
            fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                out.write_str("a source component or index")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                self.0
                    .string(value)
                    .map(ng_gateway_domain::domain::engineering_goose_publication::Step::Component)
            }
            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                u32::try_from(value)
                    .map(ng_gateway_domain::domain::engineering_goose_publication::Step::Index)
                    .map_err(|_| E::custom("invalid source index"))
            }
            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                u32::try_from(value)
                    .map(ng_gateway_domain::domain::engineering_goose_publication::Step::Index)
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

impl Decode for ng_gateway_domain::domain::engineering_goose_publication::Tag {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        let selected = super::tag(raw, scope.depth, "kind", &[("untagged", 0), ("tagged", 1)])
            .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => KindOnly::deserialize(&mut parser).map(|_| Self::Untagged),
            1 => {
                decode_json_object_body!(scope, &mut parser, ng_gateway_domain::domain::engineering_goose_publication::Tag, ng_gateway_domain::domain::engineering_goose_publication::Tag::Tagged, true, Some("kind"), {     F0 / identifier: u16 => "identifier", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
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

type PublicationAcquisition = publication::PublicationAcquisition<
    MmsMappingInput,
    GooseMappingInput,
    ng_gateway_sdk::engineering::declarations::IedContract,
>;
type PublicationChannel = publication::PublicationChannel<
    ng_gateway_domain::enums::common::Status,
    ng_gateway_domain::enums::common::ReportType,
>;
type PublicationTarget =
    publication::PublicationTarget<ng_gateway_domain::domain::configuration::ConfigurationRevision>;
type PublicationInput =
    publication::PublicationRequest<PublicationTarget, PublicationChannel, PublicationAcquisition>;
type PublishInput =
    publication::PublishRequest<PublicationInput, ng_gateway_sdk::engineering::AssetDigest>;

impl Decode for PublicationAcquisition {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        let selected = super::tag(raw, scope.depth, "protocol", &[("mms", 0), ("goose", 1)])
            .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => {
                decode_json_object_body!(scope, &mut parser, PublicationAcquisition, PublicationAcquisition::Mms, true, Some("protocol"), {     F0 / mapping: MmsMappingInput => "mapping", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / contract: Box<ng_gateway_sdk::engineering::declarations::IedContract> => "contract", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
            }
            1 => {
                decode_json_object_body!(scope, &mut parser, PublicationAcquisition, PublicationAcquisition::Goose, true, Some("protocol"), {     F0 / mapping: GooseMappingInput => "mapping", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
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

decode_json_object!(PublicationChannel, true, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / driver_id: i32 => "driver_id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / status: ng_gateway_domain::enums::common::Status => "status", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / period: Option<u32> => "period", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / report_type: ng_gateway_domain::enums::common::ReportType => "report_type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / connection_policy: ng_gateway_contracts::management::channel::ChannelConnectionPolicyRequest => "connection_policy", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / connection_config: serde_json::Value => "connection_config", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(PublicationInput, true, {
    F0 / target: PublicationTarget => "target", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / channel: PublicationChannel => "channel", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / acquisition: PublicationAcquisition => "acquisition", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for PublicationTarget {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        let selected = super::tag(raw, scope.depth, "kind", &[("create", 0), ("replace", 1)])
            .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        let result = match selected {
            0 => KindOnly::deserialize(&mut parser).map(|_| Self::Create {}),
            1 => {
                decode_json_object_body!(scope, &mut parser, PublicationTarget, PublicationTarget::Replace, true, Some("kind"), {     F0 / channel_id: i32 => "channel_id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / base_revision: ng_gateway_domain::domain::configuration::ConfigurationRevision => "base_revision", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); }; })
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
            Self::Create {} => Ok(Self::Create {}),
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

decode_json_object!(PublishInput, true, {
    F0 / proposal: PublicationInput => "proposal", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / preview_digest: ng_gateway_sdk::engineering::AssetDigest => "preview_digest", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::net_debug::HttpRequest, false, {
    F0 / method: ng_gateway_domain::domain::net_debug::HttpMethod => "method", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / url: String => "url", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / headers: Option<Vec<(String, String)>> => "headers", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / body: Option<String> => "body", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / follow_redirects: Option<bool> => "followRedirects", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / insecure_tls: Option<bool> => "insecureTls", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / max_response_bytes: Option<usize> => "maxResponseBytes", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::net_debug::PingRequest, false, {
    F0 / host: String => "host", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / count: Option<u16> => "count", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / interval_ms: Option<u64> => "intervalMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / mode: Option<ng_gateway_domain::domain::net_debug::PingMode> => "mode", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / tcp_port: Option<u16> => "tcpPort", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / payload_bytes: Option<usize> => "payloadBytes", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::net_debug::TcpConnectRequest, false, {
    F0 / host: String => "host", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / port: u16 => "port", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / read_banner: Option<bool> => "readBanner", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / banner_bytes: Option<usize> => "bannerBytes", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ConfigureApRequest, true, {
    F0 / ssid: Option<String> => "ssid", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / password: Option<String> => "password", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / channel: Option<u32> => "channel", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / country_code: Option<String> => "country_code", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / restart: Option<bool> => "restart", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ConfigureInterfaceRequest, true, {
    F0 / ip_config: IpConfigRequest => "ip_config", plain,
        { return Err(serde::de::Error::custom("missing JSON field")); },
        { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for IpConfigRequest {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct DisabledIp {
            #[serde(rename = "method")]
            _method: serde::de::IgnoredAny,
        }

        let raw = <&RawValue>::deserialize(deserializer)?;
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
            0 => decode_json_object_body!(
                scope, &mut parser, IpConfigRequest, IpConfigRequest::Dhcp,
                true, Some("method"), {
                    F0 / dns: Option<Vec<std::net::IpAddr>> => "dns", plain,
                        Default::default(), Default::default();
                    F1 / search_domains: Option<Vec<String>> => "search_domains", plain,
                        Default::default(), Default::default();
                }
            ),
            1 => decode_json_object_body!(
                scope, &mut parser, StaticIpRequest, StaticIpRequest,
                true, Some("method"), {
                    F0 / ip_address: std::net::IpAddr => "ip_address", plain,
                        { return Err(serde::de::Error::custom("missing JSON field")); },
                        { return Err(serde::de::Error::custom("missing JSON field")); };
                    F1 / prefix_length: u8 => "prefix_length", plain,
                        { return Err(serde::de::Error::custom("missing JSON field")); },
                        { return Err(serde::de::Error::custom("missing JSON field")); };
                    F2 / gateway: Option<std::net::IpAddr> => "gateway", plain,
                        Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
                    F3 / dns: Option<Vec<std::net::IpAddr>> => "dns", plain,
                        Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
                    F4 / search_domains: Option<Vec<String>> => "search_domains", plain,
                        Default::default(), Default::default();
                }
            )
            .map(Self::Static),
            2 => DisabledIp::deserialize(&mut parser).map(|_| Self::Disabled {}),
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
            Self::Static(config) => Ok(Self::Static(config.copy_value(scope)?)),
            Self::Disabled {} => Ok(Self::Disabled {}),
        }
    }
}

decode_json_object!(StaticIpRequest, true, {
    F0 / ip_address: std::net::IpAddr => "ip_address", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / prefix_length: u8 => "prefix_length", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / gateway: Option<std::net::IpAddr> => "gateway", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / dns: Option<Vec<std::net::IpAddr>> => "dns", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / search_domains: Option<Vec<String>> => "search_domains", plain, Default::default(), Default::default();
});

decode_json_object!(WifiConnectRequest, true, {
    F0 / ssid: String => "ssid", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / password: Option<String> => "password", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / bssid: Option<String> => "bssid", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / hidden: Option<bool> => "hidden", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / interface_name: Option<String> => "interface_name", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / ip_config: Option<IpConfigRequest> => "ip_config", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(WifiDisconnectRequest, true, {
    F0 / interface_name: Option<String> => "interface_name", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / disable_autoconnect: bool => "disable_autoconnect", plain, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_domain::domain::point::NewPoint, false, {
    F0 / device_id: i32 => "deviceId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / key: String => "key", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / r#type: ng_gateway_domain::enums::common::DataPointType => "type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / data_type: ng_gateway_domain::enums::common::DataType => "dataType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / access_mode: ng_gateway_domain::enums::common::AccessMode => "accessMode", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / unit: Option<String> => "unit", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / min_value: Option<f64> => "minValue", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F8 / max_value: Option<f64> => "maxValue", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F9 / transform_data_type: Option<ng_gateway_domain::enums::common::DataType> => "transformDataType", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F10 / transform_scale: Option<f64> => "transformScale", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F11 / transform_offset: Option<f64> => "transformOffset", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F12 / transform_negate: bool => "transformNegate", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F13 / driver_config: serde_json::Value => "driverConfig", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_contracts::management::point::PointUpdateRequest, true, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / device_id: i32 => "device_id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / key: String => "key", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / r#type: i16 => "type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / data_type: ng_gateway_models::value::data_type::DataType => "data_type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / access_mode: i16 => "access_mode", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / unit: ng_gateway_models::change::NullablePatch<String> => "unit", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F8 / min_value: ng_gateway_models::change::NullablePatch<f64> => "min_value", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F9 / max_value: ng_gateway_models::change::NullablePatch<f64> => "max_value", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F10 / transform_data_type: ng_gateway_models::change::NullablePatch<ng_gateway_models::value::data_type::DataType> => "transform_data_type", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F11 / transform_scale: ng_gateway_models::change::NullablePatch<f64> => "transform_scale", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F12 / transform_offset: ng_gateway_models::change::NullablePatch<f64> => "transform_offset", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F13 / transform_negate: bool => "transform_negate", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F14 / driver_config: serde_json::Value => "driver_config", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::point::WritePointPayload, true, {
    F0 / expected_channel_id: Option<i32> => "expectedChannelId", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / expected_device_id: Option<i32> => "expectedDeviceId", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / point_id: i32 => "pointId", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / value: serde_json::Value => "value", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / idempotency_key: String => "idempotencyKey", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / expected_configuration_revision: Option<String> => "expectedConfigurationRevision", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::role::NewRole, false, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / code: String => "code", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / sort: Option<i32> => "sort", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / r#type: ng_gateway_domain::enums::role::RoleType => "type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / additional_info: Option<serde_json::Value> => "additional_info", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::role::UpdateRole, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / code: String => "code", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / sort: Option<Option<i32>> => "sort", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / r#type: ng_gateway_domain::enums::role::RoleType => "type", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / additional_info: Option<Option<serde_json::Value>> => "additional_info", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_contracts::management::system_logs::SystemLogDownloadRequest, true, {
    F0 / files: Vec<String> => "files", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::system_settings::PatchLoggingFileOutputRequest, false, {
    F0 / enabled: Option<bool> => "enabled", plain, Default::default(), Default::default();
    F1 / dir: Option<String> => "dir", plain, Default::default(), Default::default();
    F2 / rotation: Option<ng_gateway_domain::domain::system_settings::PatchLoggingFileRotationRequest> => "rotation", plain, Default::default(), Default::default();
    F3 / retention: Option<ng_gateway_domain::domain::system_settings::PatchLoggingFileRetentionRequest> => "retention", plain, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_domain::domain::system_settings::PatchLoggingOutputSettingsRequest, false, {
    F0 / format: Option<ng_gateway_domain::domain::system_settings::LoggingOutputFormat> => "format", plain, Default::default(), Default::default();
    F1 / include_span_fields: Option<bool> => "includeSpanFields", plain, Default::default(), Default::default();
    F2 / file: Option<ng_gateway_domain::domain::system_settings::PatchLoggingFileOutputRequest> => "file", plain, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_domain::domain::user::NewUser, true, {
    F0 / username: String => "username", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / password: String => "password", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / nickname: String => "nickname", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / avatar: Option<String> => "avatar", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / phone: Option<String> => "phone", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / email: Option<String> => "email", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / additional_info: Option<serde_json::Value> => "additionalInfo", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
});

decode_json_object!(ng_gateway_domain::domain::user::ResetUserPassword, false, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / new_password: Option<String> => "newPassword", plain, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_domain::domain::user::UpdateUser, true, {
    F0 / id: i32 => "id", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / nickname: String => "nickname", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / avatar: Option<Option<String>> => "avatar", present, Default::default(), Default::default();
    F3 / phone: Option<Option<String>> => "phone", present, Default::default(), Default::default();
    F4 / email: Option<Option<String>> => "email", present, Default::default(), Default::default();
    F5 / additional_info: Option<Option<serde_json::Value>> => "additionalInfo", present, Default::default(), Default::default();
});

decode_json_object!(ng_gateway_domain::domain::action::Parameter, false, {
    F0 / name: String => "name", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / key: String => "key", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F2 / data_type: ng_gateway_models::value::data_type::DataType => "dataType", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F3 / required: bool => "required", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F4 / default_value: Option<serde_json::Value> => "defaultValue", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F5 / max_value: Option<f64> => "maxValue", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F6 / min_value: Option<f64> => "minValue", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F7 / transform_data_type: Option<ng_gateway_models::value::data_type::DataType> => "transformDataType", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F8 / transform_scale: Option<f64> => "transformScale", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F9 / transform_offset: Option<f64> => "transformOffset", plain, Default::default(), { return Err(serde::de::Error::custom("missing JSON field")); };
    F10 / transform_negate: bool => "transformNegate", plain, Default::default(), Default::default();
    F11 / driver_config: serde_json::Value => "driverConfig", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

impl Decode for ng_gateway_domain::domain::action::Parameters {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        <Vec<ng_gateway_domain::domain::action::Parameter>>::decode(scope, deserializer).map(Self)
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
