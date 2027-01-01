//! Closed adapters derived from the canonical HTTP DTO declarations.

use super::{Decode, Failure, Fixed, Scope};
use chrono::{DateTime, Utc};
use fallible_collections::FallibleBox;
use goose::MappingRequest as GooseMappingRequest;
use mms::{
    ControlPolicy as MmsControlPolicy, MappingRequest, ReportPointMapping as MmsReportPointMapping,
    SelectionClass,
};
use ng_gateway_models::{
    change::{NullablePatch, Patch},
    control::{binding::PhysicalAuthorityId, method::ActionTarget},
    identity::{ConfigurationRevision, IntentFingerprint},
    value::{data_type::DataType, range::NumericBound},
};
use ng_gateway_sdk::{
    engineering::{
        declarations::{
            DocumentReference, DocumentRole, Edition, IedContract, ObjectComponent, ObjectScope,
            PartDeclaration, StandardPart, SubstitutionDeclaration, SupportDeclaration,
        },
        namespaces::{
            MappingPrimitive, NamespaceBasis, NamespaceRules, NamespaceService, PresenceRules,
        },
        AssetDigest,
    },
    northward::{model::QueuePolicy, types::DropPolicy},
    retry::RetryPolicy,
    southward::model::ConnectionPolicy,
};
use publication::{
    PublicationAcquisition as PublicationPublicationAcquisition,
    PublicationChannel as PublicationPublicationChannel, PublicationRequest,
    PublicationTarget as PublicationPublicationTarget,
};
use std::{
    alloc::Layout,
    fmt::{Formatter, Result as FmtResult},
    net::IpAddr,
};
use uuid::Uuid;

use ng_gateway_contracts::management::{
    action::{ActionCreateRequest, ActionParameter, ActionUpdateRequest},
    app_queue::{AppQueueChangeRequest, AppQueueEditRequest},
    app_sub::{AppSubCreateRequest, AppSubUpdateRequest},
    channel::{
        ChannelConnectionPolicyRequest, ChannelCreateRequest, ChannelPeriod, ChannelUpdateRequest,
    },
    connection::DecimalU64,
    control::{ControlCancelRequest, ControlKind, ControlReconcileRequest, SubmitControl},
    device::{DeviceCreateRequest, DeviceUpdateRequest},
    engineering::{
        browse::location::{BrowseLocation, BrowseRequest},
        comparison::{AssetSelection, ComparisonRequest, ComparisonStatusView},
        publication::{
            mapping::{goose, mms},
            request as publication,
        },
    },
    identity::{AuthLoginRequest, AuthPasswordRequest, AuthTicketEndpoint, AuthTicketRequest},
    network::request::{
        ConfigureApRequest, ConfigureInterfaceRequest, IpConfigRequest, StaticIpRequest,
        WifiConnectRequest, WifiDisconnectRequest,
    },
    point::{PointCreateRequest, PointUpdateRequest},
    system_logs::{SystemLogCleanupRequest, SystemLogDownloadRequest},
    topology::{BatchDeleteRequest, ClearByChannelRequest, ClearByDeviceRequest},
};
use ng_gateway_domain::{
    authentication::RolePermission,
    domain::{
        app::{ChangeAppStatus, NewApp, UpdateApp},
        branding::UpdateBrandingTitle,
        channel::ChangeChannelStatus,
        configuration::{ActivateRequest, ActivationRecovery},
        control_request::{CreateControlAuthority, ProposeControlRoute, VerifyControlAuthority},
        device::ChangeDeviceStatus,
        engineering::{
            AssetSelection as EngineeringAssetSelection, ComparisonStatus, ControlPolicy,
            FieldTarget, MappingPurpose, NodeComponent, PointMapping, ReportMapping,
            ReportPointMapping, ReportReservation, SelectionClass as EngineeringSelectionClass,
        },
        engineering_goose::SourceRequest,
        engineering_goose_publication::{
            Device, Field as GoosePublicationField, Point, Source,
            Step as EngineeringGoosePublicationStep, Tag, TrafficDomain,
        },
        net_debug::{HttpMethod, HttpRequest, PingMode, PingRequest, TcpConnectRequest},
        resource_alarm::{QuotaAlarmAction, QuotaAlarmRuleEdit},
        resource_quota::{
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
            ExtensionStoreQuotaPatch, QuotaAmount, QuotaChangeRequest, QuotaEdit,
        },
        role::{ChangeRoleStatus, NewRole, UpdateRole},
        system_settings::{
            LogLevel, LoggingOutputFormat, LoggingRotationMode, LoggingTimeRotation,
            PatchCollectorSettingsRequest, PatchLoggingCleanupSettingsRequest,
            PatchLoggingControlSettingsRequest, PatchLoggingFileOutputRequest,
            PatchLoggingFileRetentionRequest, PatchLoggingFileRotationRequest,
            PatchLoggingOutputSettingsRequest, PatchNorthwardSettingsRequest,
            PatchRetryPolicyRequest, PatchSouthwardSettingsRequest, SetAppLogLevelRequest,
            SetChannelLogLevelRequest, SetGlobalLogLevelRequest,
        },
        user::{ChangeUserStatus, NewUser, ResetUserPassword, UpdateUser},
    },
    enums::{
        common::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        role::RoleType,
    },
};

use serde::{
    de::{Error as DeserializeError, IgnoredAny, Visitor},
    Deserialize, Deserializer,
};
use serde_json::{
    value::RawValue, Deserializer as SerdeJsonDeserializer, Error as JsonError, Value,
};

impl Fixed for [u8; 6] {}

impl Fixed for bool {}

impl Fixed for char {}

impl Fixed for f32 {}

impl Fixed for f64 {}
impl Fixed for IntentFingerprint {}

impl Fixed for NumericBound {}

impl Fixed for i128 {}

impl Fixed for i16 {}

impl Fixed for i32 {}

impl Fixed for i64 {}

impl Fixed for i8 {}

impl Fixed for isize {}

impl Fixed for IpAddr {}

impl Fixed for ChannelPeriod {}

impl Fixed for ChannelConnectionPolicyRequest {}

impl Fixed for u128 {}

impl Fixed for u16 {}

impl Fixed for u32 {}

impl Fixed for u64 {}

impl Fixed for u8 {}

impl Fixed for usize {}

impl Fixed for Uuid {}

impl Fixed for DateTime<Utc> {}

impl Fixed for ChangeChannelStatus {}

impl Fixed for ClearByChannelRequest {}

impl Fixed for ClearByDeviceRequest {}

impl Fixed for ChangeDeviceStatus {}

impl Fixed for DecimalU64 {}

impl Fixed for SelectionClass {}

impl Fixed for TrafficDomain {}

impl Fixed for HttpMethod {}

impl Fixed for PingMode {}

impl Fixed for QuotaAlarmRuleEdit {}

impl Fixed for QuotaAmount {}

impl Fixed for ChangeRoleStatus {}

impl Fixed for SystemLogCleanupRequest {}

impl Fixed for LogLevel {}

impl Fixed for LoggingOutputFormat {}

impl Fixed for LoggingRotationMode {}

impl Fixed for LoggingTimeRotation {}

impl Fixed for PatchCollectorSettingsRequest {}

impl Fixed for PatchLoggingCleanupSettingsRequest {}

impl Fixed for PatchLoggingControlSettingsRequest {}

impl Fixed for PatchLoggingFileRetentionRequest {}

impl Fixed for PatchLoggingFileRotationRequest {}

impl Fixed for PatchNorthwardSettingsRequest {}

impl Fixed for PatchRetryPolicyRequest {}

impl Fixed for PatchSouthwardSettingsRequest {}

impl Fixed for SetAppLogLevelRequest {}

impl Fixed for SetChannelLogLevelRequest {}

impl Fixed for SetGlobalLogLevelRequest {}

impl Fixed for ChangeUserStatus {}

impl Fixed for AccessMode {}

impl Fixed for CollectionType {}

impl Fixed for DataPointType {}

impl Fixed for DataType {}

impl Fixed for ReportType {}

impl Fixed for Status {}

impl Fixed for RoleType {}

impl Fixed for PhysicalAuthorityId {}

impl Fixed for DocumentRole {}

impl Fixed for Edition {}

impl Fixed for StandardPart {}

impl Fixed for SupportDeclaration {}

impl Fixed for MappingPrimitive {}

impl Fixed for NamespaceRules {}

impl Fixed for PresenceRules {}

impl Fixed for QueuePolicy {}

impl Fixed for DropPolicy {}

impl Fixed for RetryPolicy {}

impl Fixed for ConnectionPolicy {}

impl Fixed for AuthTicketEndpoint {}

decode_json_object!(QuotaAlarmAction, true, {
    F0 / acknowledge: bool => "acknowledge", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / silence_until: Option<DateTime<Utc>> => "silenceUntil", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / reason: String => "reason", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

// These closed requests retain only fixed values. Use the same object-only Serde roots
// for actual HTTP and contract fixtures without creating a second spelling table.
impl Fixed for AppQueueEditRequest {}

impl Fixed for AppQueueChangeRequest {}

// The file CAS, runtime CAS and idempotency envelope are identical across all typed policies.
macro_rules! quota_payloads {
    ($patch:ty, $edit:ident, $change:ident) => {
        impl Fixed for $patch {}
        type $edit = QuotaEdit<$patch>;
        type $change = QuotaChangeRequest<$patch>;

        decode_json_object!($edit, true, {
            F0 / expected_source_hash: Option<String> => "expectedSourceHash", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
            F1 / expected_owner_id: uuid::Uuid => "expectedOwnerId", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
            F2 / expected_policy_revision: ng_gateway_domain::domain::resource_quota::QuotaAmount => "expectedPolicyRevision", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
            F3 / patch: $patch => "patch", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
        });

        decode_json_object!($change, true, {
            F0 / request_id: uuid::Uuid => "requestId", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
            F1 / edit: $edit => "edit", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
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

decode_json_object!(RolePermission, true, {
    F0 / kind: String => "kind", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / resource: String => "resource", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / operation: String => "operation", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

impl Decode for ActionTarget {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let input = <&RawValue>::deserialize(deserializer)?;
        let len = input.get().len();
        if len > 131072 {
            return Err(D::Error::custom(
                "action target exceeds the configured limit",
            ));
        }
        let peak = len.saturating_mul(32).saturating_add(512);
        scope.reserve::<D::Error>(peak)?;
        let target: Self = serde_json::from_str(input.get())
            .map_err(|_| D::Error::custom("invalid action target"))?;
        let retained = target.retained_bytes();
        scope.release::<D::Error>(
            peak.checked_sub(retained)
                .ok_or_else(|| D::Error::custom("target reservation exceeded"))?,
        )?;
        Ok(target)
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        scope.reserve::<Failure>(self.retained_bytes())?;
        Ok(self.clone())
    }
}

decode_json_object!(ActionCreateRequest, true, {
    F0 / device_id: i32 => "device_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / command: String => "command", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / inputs: Vec<ActionParameter> => "inputs", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / target: ActionTarget => "target", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ActionUpdateRequest, true, {
    F0 / id: i32 => "id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / device_id: i32 => "device_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / command: String => "command", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / inputs: Vec<ActionParameter> => "inputs", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / target: ActionTarget => "target", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ChangeAppStatus, false, {
    F0 / id: i32 => "id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / status: Status => "status", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / expected_revision: String => "expectedRevision", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(NewApp, false, {
    F0 / plugin_id: i32 => "pluginId", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / description: Option<String> => "description", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / config: Value => "config", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / retry_policy: RetryPolicy => "retryPolicy", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / queue_policy: QueuePolicy => "queuePolicy", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(UpdateApp, false, {
    F0 / id: i32 => "id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / description: Option<Option<String>> => "description", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / config: Value => "config", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / retry_policy: RetryPolicy => "retryPolicy", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / queue_policy: Option<QueuePolicy> => "queuePolicy", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / expected_revision: String => "expectedRevision", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(AppSubCreateRequest, true, {
    F0 / app_id: i32 => "app_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / all_devices: bool => "all_devices", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / device_ids: Option<Vec<i32>> => "device_ids", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / priority: i16 => "priority", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(AppSubUpdateRequest, true, {
    F0 / id: i32 => "id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / all_devices: Patch<bool> => "all_devices", plain, Default::default(), Default::default();
    F2 / device_ids: NullablePatch<Vec<i32>> => "device_ids", plain, Default::default(), Default::default();
    F3 / priority: Patch<i16> => "priority", plain, Default::default(), Default::default();
});

decode_json_object!(AuthLoginRequest, true, {
    F0 / request_id: Uuid => "request_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / username: Option<String> => "username", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / password: Option<String> => "password", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(AuthPasswordRequest, true, {
    F0 / old_password: String => "old_password", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / new_password: String => "new_password", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});
decode_json_object!(AuthTicketRequest, true, {
    F0 / endpoint: AuthTicketEndpoint => "endpoint", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(UpdateBrandingTitle, false, {
    F0 / title: String => "title", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ChannelCreateRequest, true, {
    F0 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / driver_id: i32 => "driver_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / collection_type: i16 => "collection_type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / period: Option<u32> => "period", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / report_type: i16 => "report_type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / connection_policy: ChannelConnectionPolicyRequest => "connection_policy", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / driver_config: Value => "driver_config", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F7 / status: i16 => "status", plain, Default::default(), Default::default();
});

decode_json_object!(ChannelUpdateRequest, true, {
    F0 / id: i32 => "id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / driver_id: i32 => "driver_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / collection_type: i16 => "collection_type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / period: ChannelPeriod => "period", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / report_type: i16 => "report_type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / connection_policy: ChannelConnectionPolicyRequest => "connection_policy", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F7 / driver_config: Value => "driver_config", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F8 / retained_driver_fields: Vec<String> => "retained_driver_fields", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(BatchDeleteRequest, true, {
    F0 / ids: Vec<i32> => "ids", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ActivateRequest, true, {
    F0 / expected_revision: ConfigurationRevision => "expectedRevision", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / recovery: ActivationRecovery => "recovery", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

impl Decode for ConfigurationRevision {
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

impl Decode for ActivationRecovery {
    fn decode<'de, D: Deserializer<'de>>(_: &mut Scope, deserializer: D) -> Result<Self, D::Error> {
        Self::deserialize(deserializer)
    }
    fn copy_value(&self, _: &mut Scope) -> Result<Self, Failure> {
        Ok(*self)
    }
}

decode_json_object!(ControlCancelRequest, true, {
    F0 / idempotency_key: String => "idempotency_key", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / expected_fingerprint: IntentFingerprint => "expected_fingerprint", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / reason: String => "reason", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(CreateControlAuthority, true, {
    F0 / authority_id: PhysicalAuthorityId => "authorityId", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / label: String => "label", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ProposeControlRoute, true, {
    F0 / authority_id: PhysicalAuthorityId => "authorityId", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / channel_id: i32 => "channelId", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / expected_revision: Option<String> => "expectedRevision", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / route_snapshot: Value => "routeSnapshot", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / reason: String => "reason", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ControlReconcileRequest, true, {
    F0 / expected_fingerprint: IntentFingerprint => "expected_fingerprint", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / reason: String => "reason", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / evidence: Value => "evidence", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(VerifyControlAuthority, true, {
    F0 / expected_revision: String => "expectedRevision", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / reason: String => "reason", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / evidence: Value => "evidence", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(DeviceCreateRequest, true, {
    F0 / channel_id: i32 => "channel_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / device_name: String => "device_name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / device_type: String => "device_type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / driver_config: Option<Value> => "driver_config", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(DeviceUpdateRequest, true, {
    F0 / id: i32 => "id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / channel_id: i32 => "channel_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / device_name: String => "device_name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / device_type: String => "device_type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / driver_config: NullablePatch<Value> => "driver_config", plain, Default::default(), Default::default();
});

decode_json_object!(EngineeringAssetSelection, true, {
    F0 / digest: AssetDigest => "digest", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

type BrowseInputLocation = BrowseLocation<String, Vec<NodeComponent>>;
type BrowseInput = BrowseRequest<BrowseInputLocation>;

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
        let mut parser = SerdeJsonDeserializer::from_str(raw.get());
        let result = match selected {
            0 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::DataSets, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / logical_node: String => "logical_node", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            1 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::ReportControls, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / logical_node: String => "logical_node", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            2 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::DataSetMembers, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / logical_node: String => "logical_node", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / data_set: String => "data_set", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            3 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::AccessPoints, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            4 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::NetworkAddresses, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / access_point: String => "access_point", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            5 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::AddressParameters, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / access_point: String => "access_point", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / network: usize => "network", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            6 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::LogicalDevices, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            7 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::LogicalNodes, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            8 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::Data, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / logical_node: String => "logical_node", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / path: Vec<NodeComponent> => "path", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            9 => {
                decode_json_object_body!(scope, &mut parser, BrowseInputLocation, BrowseInputLocation::EnumerationValues, true, Some("kind"), {     F0 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / logical_node: String => "logical_node", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / path: Vec<NodeComponent> => "path", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            _ => Err(DeserializeError::custom("unknown JSON variant")),
        };
        scope.leave();
        let value = result.map_err(|_: JsonError| D::Error::custom("invalid tagged JSON input"))?;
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
    F0 / location: BrowseInputLocation => "location", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / offset: usize => "offset", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / limit: usize => "limit", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

type CompareSelection = AssetSelection<AssetDigest>;
type CompareInput = ComparisonRequest<AssetDigest, ComparisonStatus>;

impl Decode for ComparisonStatus {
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
    F0 / digest: AssetDigest => "digest", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(CompareInput, true, {
    F0 / declaration: CompareSelection => "declaration", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / observation: CompareSelection => "observation", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / domains: Vec<String> => "domains", domains, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / statuses: Vec<ComparisonStatus> => "statuses", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / offset: usize => "offset", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / limit: usize => "limit", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KindOnly {
    #[serde(rename = "kind")]
    _kind: IgnoredAny,
}

type MmsMappingInput = MappingRequest<PointMapping, ReportMapping>;

decode_json_object!(MmsControlPolicy, true, {
    F0 / expected_control_model: u8 => "expected_control_model", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / origin_category: u8 => "origin_category", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / origin_identifier_hex: String => "origin_identifier_hex", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / synchronism_check: bool => "synchronism_check", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / interlocking_check: bool => "interlocking_check", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / test: bool => "test", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / sbo_class: Option<SelectionClass> => "sbo_class", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F7 / selection_timeout_ms: Option<DecimalU64> => "selection_timeout_ms", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F8 / termination_timeout_ms: Option<DecimalU64> => "termination_timeout_ms", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

impl Decode for ControlPolicy {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let wire = MmsControlPolicy::decode(scope, deserializer)?;
        Ok(Self {
            expected_control_model: wire.expected_control_model,
            origin_category: wire.origin_category,
            origin_identifier_hex: wire.origin_identifier_hex,
            synchronism_check: wire.synchronism_check,
            interlocking_check: wire.interlocking_check,
            test: wire.test,
            sbo_class: wire.sbo_class.map(|value| match value {
                SelectionClass::OperateOnce => EngineeringSelectionClass::OperateOnce,
                SelectionClass::OperateMany => EngineeringSelectionClass::OperateMany,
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

impl Decode for ReportPointMapping {
    fn decode<'de, D: Deserializer<'de>>(_: &mut Scope, deserializer: D) -> Result<Self, D::Error> {
        let value = MmsReportPointMapping::deserialize(deserializer)?;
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

decode_json_object!(FieldTarget, true, {
    F0 / functional_constraint: Option<String> => "functional_constraint", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / domain: String => "domain", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / logical_node: String => "logical_node", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / path: Vec<NodeComponent> => "path", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

impl Decode for MappingPurpose {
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
                ("read", 0),
                ("parameter_write", 1),
                ("control", 2),
                ("read_write", 3),
            ],
        )
        .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = SerdeJsonDeserializer::from_str(raw.get());
        let result = match selected {
            0 => {
                decode_json_object_body!(scope, &mut parser, MappingPurpose, MappingPurpose::Read, true, Some("kind"), {     F0 / value: FieldTarget => "value", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / quality: Option<FieldTarget> => "quality", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / source_time: Option<FieldTarget> => "source_time", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            3 => {
                decode_json_object_body!(scope,&mut parser,MappingPurpose,MappingPurpose::ReadWrite,true,Some("kind"),{
                    F0 / value:FieldTarget=>"value",plain,{return Err(DeserializeError::custom("missing value"));},{return Err(DeserializeError::custom("missing value"));};
                    F1 / quality:Option<FieldTarget> =>"quality",plain,Default::default(),{return Err(DeserializeError::custom("missing quality"));};
                    F2 / source_time:Option<FieldTarget> =>"source_time",plain,Default::default(),{return Err(DeserializeError::custom("missing source time"));};
                    F3 / write:FieldTarget=>"write",plain,{return Err(DeserializeError::custom("missing writer"));},{return Err(DeserializeError::custom("missing writer"));};
                })
            }
            1 => {
                decode_json_object_body!(scope, &mut parser, MappingPurpose, MappingPurpose::ParameterWrite, true, Some("kind"), {     F0 / target: FieldTarget => "target", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            2 => {
                decode_json_object_body!(scope, &mut parser, MappingPurpose, MappingPurpose::Control, true, Some("kind"), {     F0 / target: FieldTarget => "target", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / policy: ControlPolicy => "policy", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            _ => Err(DeserializeError::custom("unknown JSON variant")),
        };
        scope.leave();
        let value = result.map_err(|_: JsonError| D::Error::custom("invalid tagged JSON input"))?;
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
            Self::ReadWrite {
                value,
                quality,
                source_time,
                write,
            } => Ok(Self::ReadWrite {
                value: value.copy_value(scope)?,
                quality: quality.copy_value(scope)?,
                source_time: source_time.copy_value(scope)?,
                write: write.copy_value(scope)?,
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
    F0 / server: usize => "server", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / access_point: Option<String> => "access_point", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / points: Vec<PointMapping> => "points", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / reports: Vec<ReportMapping> => "reports", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(NodeComponent, true, {
    F0 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / indices: Vec<u32> => "indices", indices, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(PointMapping, true, {
    F0 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / key: String => "key", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / r#type: DataPointType => "type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / unit: Option<String> => "unit", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / purpose: MappingPurpose => "purpose", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ReportMapping, true, {
    F0 / domain: String => "domain", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / logical_node: String => "logical_node", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / report_name: String => "report_name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / report_id: String => "report_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / reservation: ReportReservation => "reservation", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / points: Vec<ReportPointMapping> => "points", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

impl Decode for ReportReservation {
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
        let mut parser = SerdeJsonDeserializer::from_str(raw.get());
        let result = match selected {
            0 => KindOnly::deserialize(&mut parser).map(|_| Self::UrUnreserved),
            1 => {
                decode_json_object_body!(scope, &mut parser, ReportReservation, ReportReservation::BrTimed, true, Some("kind"), {     F0 / seconds: i16 => "seconds", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            2 => KindOnly::deserialize(&mut parser).map(|_| Self::BrImplicitNoReservationField),
            _ => Err(DeserializeError::custom("unknown JSON variant")),
        };
        scope.leave();
        let value = result.map_err(|_: JsonError| D::Error::custom("invalid tagged JSON input"))?;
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

decode_json_object!(SourceRequest, true, {
    F0 / namespaces: NamespaceBasis => "namespaces", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / declaration: EngineeringAssetSelection => "declaration", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / observation: EngineeringAssetSelection => "observation", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / domain: String => "domain", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / control: String => "control", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / access_point: String => "accessPoint", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / subnetwork: String => "subnetwork", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

type GooseMappingInput = GooseMappingRequest<Device, Source, Point>;

decode_json_object!(Device, true, {
    F0 / domain: String => "domain", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(GoosePublicationField, true, {
    F0 / member_index: usize => "member_index", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / path: Vec<EngineeringGoosePublicationStep> => "path", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(GooseMappingInput, true, {
    F0 / devices: Vec<Device> => "devices", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / sources: Vec<Source> => "sources", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / points: Vec<Point> => "points", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(Point, true, {
    F0 / source_index: usize => "source_index", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / key: String => "key", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / r#type: DataPointType => "type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / unit: Option<String> => "unit", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / value: GoosePublicationField => "value", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / quality: Option<GoosePublicationField> => "quality", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F7 / source_time: Option<GoosePublicationField> => "source_time", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(Source, true, {
    F0 / id: String => "id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / selection: SourceRequest => "selection", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / publisher: [u8; 6] => "publisher", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / tag: Tag => "tag", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / traffic_domain: TrafficDomain => "traffic_domain", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / tal_multiplier: u32 => "tal_multiplier", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / expiry_offset_ms: u32 => "expiry_offset_ms", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F7 / max_tal_ms: u32 => "max_tal_ms", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F8 / recovery_confirmations: u8 => "recovery_confirmations", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

impl Decode for EngineeringGoosePublicationStep {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct Step<'a>(&'a mut Scope);
        impl<'de> Visitor<'de> for Step<'_> {
            type Value = EngineeringGoosePublicationStep;
            fn expecting(&self, out: &mut Formatter<'_>) -> FmtResult {
                out.write_str("a source component or index")
            }
            fn visit_str<E: DeserializeError>(self, value: &str) -> Result<Self::Value, E> {
                self.0
                    .string(value)
                    .map(EngineeringGoosePublicationStep::Component)
            }
            fn visit_u64<E: DeserializeError>(self, value: u64) -> Result<Self::Value, E> {
                u32::try_from(value)
                    .map(EngineeringGoosePublicationStep::Index)
                    .map_err(|_| E::custom("invalid source index"))
            }
            fn visit_i64<E: DeserializeError>(self, value: i64) -> Result<Self::Value, E> {
                u32::try_from(value)
                    .map(EngineeringGoosePublicationStep::Index)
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

impl Decode for Tag {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        let selected = super::tag(raw, scope.depth, "kind", &[("untagged", 0), ("tagged", 1)])
            .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = SerdeJsonDeserializer::from_str(raw.get());
        let result = match selected {
            0 => KindOnly::deserialize(&mut parser).map(|_| Self::Untagged),
            1 => {
                decode_json_object_body!(scope, &mut parser, Tag, Tag::Tagged, true, Some("kind"), {     F0 / identifier: u16 => "identifier", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / priority: u8 => "priority", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            _ => Err(DeserializeError::custom("unknown JSON variant")),
        };
        scope.leave();
        let value = result.map_err(|_: JsonError| D::Error::custom("invalid tagged JSON input"))?;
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

type PublicationAcquisition =
    PublicationPublicationAcquisition<MmsMappingInput, GooseMappingInput, IedContract>;
type PublicationChannel = PublicationPublicationChannel<Status, ReportType>;
type PublicationTarget = PublicationPublicationTarget<ConfigurationRevision>;
type PublicationInput =
    PublicationRequest<PublicationTarget, PublicationChannel, PublicationAcquisition>;

impl Decode for PublicationAcquisition {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        let selected = super::tag(raw, scope.depth, "protocol", &[("mms", 0), ("goose", 1)])
            .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = SerdeJsonDeserializer::from_str(raw.get());
        let result = match selected {
            0 => {
                decode_json_object_body!(scope, &mut parser, PublicationAcquisition, PublicationAcquisition::Mms, true, Some("protocol"), {     F0 / mapping: MmsMappingInput => "mapping", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / contract: Box<IedContract> => "contract", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            1 => {
                decode_json_object_body!(scope, &mut parser, PublicationAcquisition, PublicationAcquisition::Goose, true, Some("protocol"), {     F0 / mapping: GooseMappingInput => "mapping", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            _ => Err(DeserializeError::custom("unknown JSON variant")),
        };
        scope.leave();
        let value = result.map_err(|_: JsonError| D::Error::custom("invalid tagged JSON input"))?;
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
    F0 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / driver_id: i32 => "driver_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / status: Status => "status", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / period: Option<u32> => "period", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / report_type: ReportType => "report_type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / connection_policy: ChannelConnectionPolicyRequest => "connection_policy", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / connection_config: Value => "connection_config", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(PublicationInput, true, {
    F0 / target: PublicationTarget => "target", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / channel: PublicationChannel => "channel", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / acquisition: PublicationAcquisition => "acquisition", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

impl Decode for PublicationTarget {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        let selected = super::tag(raw, scope.depth, "kind", &[("create", 0), ("extend", 1)])
            .map_err(D::Error::custom)?;
        scope.enter::<D::Error>()?;
        let mut parser = SerdeJsonDeserializer::from_str(raw.get());
        let result = match selected {
            0 => KindOnly::deserialize(&mut parser).map(|_| Self::Create {}),
            1 => {
                decode_json_object_body!(scope, &mut parser, PublicationTarget, PublicationTarget::Extend, true, Some("kind"), {     F0 / channel_id: i32 => "channel_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / base_revision: ConfigurationRevision => "base_revision", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); }; })
            }
            _ => Err(DeserializeError::custom("unknown JSON variant")),
        };
        scope.leave();
        let value = result.map_err(|_: JsonError| D::Error::custom("invalid tagged JSON input"))?;
        parser
            .end()
            .map_err(|_| D::Error::custom("invalid tagged JSON input"))?;
        Ok(value)
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        match self {
            Self::Create {} => Ok(Self::Create {}),
            Self::Extend {
                channel_id,
                base_revision,
            } => Ok(Self::Extend {
                channel_id: channel_id.copy_value(scope)?,
                base_revision: base_revision.copy_value(scope)?,
            }),
        }
    }
}

decode_json_object!(HttpRequest, false, {
    F0 / method: HttpMethod => "method", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / url: String => "url", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / headers: Option<Vec<(String, String)>> => "headers", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / body: Option<String> => "body", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / follow_redirects: Option<bool> => "followRedirects", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / insecure_tls: Option<bool> => "insecureTls", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F7 / max_response_bytes: Option<usize> => "maxResponseBytes", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(PingRequest, false, {
    F0 / host: String => "host", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / count: Option<u16> => "count", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / interval_ms: Option<u64> => "intervalMs", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / mode: Option<PingMode> => "mode", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / tcp_port: Option<u16> => "tcpPort", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / payload_bytes: Option<usize> => "payloadBytes", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(TcpConnectRequest, false, {
    F0 / host: String => "host", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / port: u16 => "port", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / timeout_ms: Option<u64> => "timeoutMs", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / read_banner: Option<bool> => "readBanner", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / banner_bytes: Option<usize> => "bannerBytes", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ConfigureApRequest, true, {
    F0 / ssid: Option<String> => "ssid", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / password: Option<String> => "password", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / channel: Option<u32> => "channel", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / country_code: Option<String> => "country_code", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / restart: Option<bool> => "restart", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ConfigureInterfaceRequest, true, {
    F0 / ip_config: IpConfigRequest => "ip_config", plain,
        { return Err(DeserializeError::custom("missing JSON field")); },
        { return Err(DeserializeError::custom("missing JSON field")); };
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
            _method: IgnoredAny,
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
        let mut parser = SerdeJsonDeserializer::from_str(raw.get());
        let result = match selected {
            0 => decode_json_object_body!(
                scope, &mut parser, IpConfigRequest, IpConfigRequest::Dhcp,
                true, Some("method"), {
                    F0 / dns: Option<Vec<IpAddr>> => "dns", plain,
                        Default::default(), Default::default();
                    F1 / search_domains: Option<Vec<String>> => "search_domains", plain,
                        Default::default(), Default::default();
                }
            ),
            1 => decode_json_object_body!(
                scope, &mut parser, StaticIpRequest, StaticIpRequest,
                true, Some("method"), {
                    F0 / ip_address: IpAddr => "ip_address", plain,
                        { return Err(DeserializeError::custom("missing JSON field")); },
                        { return Err(DeserializeError::custom("missing JSON field")); };
                    F1 / prefix_length: u8 => "prefix_length", plain,
                        { return Err(DeserializeError::custom("missing JSON field")); },
                        { return Err(DeserializeError::custom("missing JSON field")); };
                    F2 / gateway: Option<IpAddr> => "gateway", plain,
                        Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
                    F3 / dns: Option<Vec<IpAddr>> => "dns", plain,
                        Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
                    F4 / search_domains: Option<Vec<String>> => "search_domains", plain,
                        Default::default(), Default::default();
                }
            )
            .map(Self::Static),
            2 => DisabledIp::deserialize(&mut parser).map(|_| Self::Disabled {}),
            _ => Err(DeserializeError::custom("unknown JSON variant")),
        };
        scope.leave();
        let value = result.map_err(|_: JsonError| D::Error::custom("invalid tagged JSON input"))?;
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
    F0 / ip_address: IpAddr => "ip_address", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / prefix_length: u8 => "prefix_length", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / gateway: Option<IpAddr> => "gateway", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / dns: Option<Vec<IpAddr>> => "dns", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / search_domains: Option<Vec<String>> => "search_domains", plain, Default::default(), Default::default();
});

decode_json_object!(WifiConnectRequest, true, {
    F0 / ssid: String => "ssid", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / password: Option<String> => "password", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / bssid: Option<String> => "bssid", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / hidden: Option<bool> => "hidden", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / interface_name: Option<String> => "interface_name", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / ip_config: Option<IpConfigRequest> => "ip_config", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(WifiDisconnectRequest, true, {
    F0 / interface_name: Option<String> => "interface_name", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / disable_autoconnect: bool => "disable_autoconnect", plain, Default::default(), Default::default();
});

decode_json_object!(PointCreateRequest, true, {
    F0 / device_id: i32 => "device_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / key: String => "key", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / r#type: i16 => "type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / data_type: DataType => "data_type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / access_mode: i16 => "access_mode", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / unit: Option<String> => "unit", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F7 / min_value: Option<NumericBound> => "min_value", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F8 / max_value: Option<NumericBound> => "max_value", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F9 / transform_data_type: Option<DataType> => "transform_data_type", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F10 / transform_scale: Option<f64> => "transform_scale", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F11 / transform_offset: Option<f64> => "transform_offset", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F12 / transform_negate: bool => "transform_negate", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F13 / driver_config: Value => "driver_config", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(PointUpdateRequest, true, {
    F0 / id: i32 => "id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / device_id: i32 => "device_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / key: String => "key", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / r#type: i16 => "type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / data_type: DataType => "data_type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / access_mode: i16 => "access_mode", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F7 / unit: NullablePatch<String> => "unit", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F8 / min_value: NullablePatch<NumericBound> => "min_value", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F9 / max_value: NullablePatch<NumericBound> => "max_value", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F10 / transform_data_type: NullablePatch<DataType> => "transform_data_type", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F11 / transform_scale: NullablePatch<f64> => "transform_scale", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F12 / transform_offset: NullablePatch<f64> => "transform_offset", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F13 / transform_negate: bool => "transform_negate", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F14 / driver_config: Value => "driver_config", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

impl Fixed for ControlKind {}

decode_json_object!(SubmitControl, true, {
    F0 / operation: ControlKind => "operation", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / target_id: i32 => "target_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / input: Value => "input", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / idempotency_key: String => "idempotency_key", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / expected_channel_id: i32 => "expected_channel_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / expected_device_id: i32 => "expected_device_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / expected_configuration_revision: String => "expected_configuration_revision", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F7 / timeout_ms: Option<u32> => "timeout_ms", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(NewRole, false, {
    F0 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / code: String => "code", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / sort: Option<i32> => "sort", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / r#type: RoleType => "type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / additional_info: Option<Value> => "additional_info", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(UpdateRole, false, {
    F0 / id: i32 => "id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / code: String => "code", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / sort: Option<Option<i32>> => "sort", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / r#type: RoleType => "type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / additional_info: Option<Option<Value>> => "additional_info", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(SystemLogDownloadRequest, true, {
    F0 / files: Vec<String> => "files", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(PatchLoggingFileOutputRequest, false, {
    F0 / enabled: Option<bool> => "enabled", plain, Default::default(), Default::default();
    F1 / dir: Option<String> => "dir", plain, Default::default(), Default::default();
    F2 / rotation: Option<PatchLoggingFileRotationRequest> => "rotation", plain, Default::default(), Default::default();
    F3 / retention: Option<PatchLoggingFileRetentionRequest> => "retention", plain, Default::default(), Default::default();
});

decode_json_object!(PatchLoggingOutputSettingsRequest, false, {
    F0 / format: Option<LoggingOutputFormat> => "format", plain, Default::default(), Default::default();
    F1 / include_span_fields: Option<bool> => "includeSpanFields", plain, Default::default(), Default::default();
    F2 / file: Option<PatchLoggingFileOutputRequest> => "file", plain, Default::default(), Default::default();
});

decode_json_object!(NewUser, true, {
    F0 / username: String => "username", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / password: String => "password", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / nickname: String => "nickname", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / avatar: Option<String> => "avatar", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / phone: Option<String> => "phone", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / email: Option<String> => "email", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / additional_info: Option<Value> => "additionalInfo", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ResetUserPassword, false, {
    F0 / id: i32 => "id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / new_password: Option<String> => "newPassword", plain, Default::default(), Default::default();
});

decode_json_object!(UpdateUser, true, {
    F0 / id: i32 => "id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / nickname: String => "nickname", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / avatar: Option<Option<String>> => "avatar", present, Default::default(), Default::default();
    F3 / phone: Option<Option<String>> => "phone", present, Default::default(), Default::default();
    F4 / email: Option<Option<String>> => "email", present, Default::default(), Default::default();
    F5 / additional_info: Option<Option<Value>> => "additionalInfo", present, Default::default(), Default::default();
});

decode_json_object!(ActionParameter, true, {
    F0 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / key: String => "key", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / data_type: DataType => "data_type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / required: bool => "required", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / default_value: Option<Value> => "default_value", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / max_value: Option<NumericBound> => "max_value", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / min_value: Option<NumericBound> => "min_value", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F7 / transform_data_type: Option<DataType> => "transform_data_type", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F8 / transform_scale: Option<f64> => "transform_scale", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F9 / transform_offset: Option<f64> => "transform_offset", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F10 / transform_negate: bool => "transform_negate", plain, Default::default(), Default::default();
    F11 / driver_config: Value => "driver_config", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

impl Decode for AssetDigest {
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

decode_json_object!(DocumentReference, true, {
    F0 / digest: AssetDigest => "digest", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / roles: Vec<DocumentRole> => "roles", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / label: String => "label", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / locator: Option<String> => "locator", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(IedContract, true, {
    F0 / manufacturer: Option<String> => "manufacturer", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / model: Option<String> => "model", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / firmware: Option<String> => "firmware", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / domains: Vec<String> => "domains", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / documents: Vec<DocumentReference> => "documents", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / parts: Vec<PartDeclaration> => "parts", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / substitution: Vec<SubstitutionDeclaration> => "substitution", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ObjectComponent, true, {
    F0 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / indices: Vec<u32> => "indices", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ObjectScope, true, {
    F0 / domain: String => "domain", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / logical_node: String => "logicalNode", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / path: Vec<ObjectComponent> => "path", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(PartDeclaration, true, {
    F0 / part: StandardPart => "part", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / edition: Edition => "edition", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / publication: String => "publication", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / sources: Vec<AssetDigest> => "sources", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(SubstitutionDeclaration, true, {
    F0 / support: SupportDeclaration => "support", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / source: AssetDigest => "source", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / locator: String => "locator", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / objects: Vec<ObjectScope> => "objects", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(NamespaceBasis, true, {
    F0 / rules: NamespaceRules => "rules", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / presence_rules: PresenceRules => "presenceRules", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / data: Vec<AssetDigest> => "data", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / services: Vec<NamespaceService> => "services", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(NamespaceService, true, {
    F0 / service: AssetDigest => "service", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / applicability: AssetDigest => "applicability", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / data: AssetDigest => "data", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / primitives: Vec<MappingPrimitive> => "primitives", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

impl Decode for Box<IedContract> {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        scope.reserve::<D::Error>(Layout::new::<IedContract>().size())?;
        let value = IedContract::decode(scope, deserializer)?;
        <Box<_> as FallibleBox<_>>::try_new(value).map_err(|_| {
            scope.exhausted = true;
            D::Error::custom("admitted JSON Box allocation failed")
        })
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        scope.reserve::<Failure>(Layout::new::<IedContract>().size())?;
        let value = (**self).copy_value(scope)?;
        <Box<_> as FallibleBox<_>>::try_new(value).map_err(|_| {
            scope.exhausted = true;
            Failure::Capacity
        })
    }
}
