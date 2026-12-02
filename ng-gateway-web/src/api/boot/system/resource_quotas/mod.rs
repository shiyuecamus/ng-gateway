//! Quota observations from the real gateway and channel owning subsystems.

use super::{
    super::{app, channel},
    SettingsRead,
};

use crate::{
    extractors::ValidatedPath,
    ingress::{decode::Decode, RequestArrival, RequestJson},
    middleware::RequestContext,
    rbac::has_permission,
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::{
    http::Method,
    web::{self, ServiceConfig},
};
use ng_gateway_common::settings::resource_quotas::{self as quota_file, QuotaPolicyPreview};
use ng_gateway_domain::{
    authentication::Permission,
    domain::{
        common::PathId,
        resource_quota::{
            app_configuration::{AppConfigurationQuotaPatch, AppConfigurationQuotaSnapshot},
            auth_admission::{AuthAdmissionQuotaPatch, AuthAdmissionQuotaSnapshot},
            authorization_policy::{
                AuthorizationPolicyQuotaKey, AuthorizationPolicyQuotaPatch,
                AuthorizationPolicyQuotaSnapshot,
            },
            capability_admission::{
                CapabilityAdmissionQuotaKey, CapabilityAdmissionQuotaPatch,
                CapabilityAdmissionQuotaSnapshot,
            },
            control_admission::{ControlAdmissionQuotaPatch, ControlAdmissionQuotaSnapshot},
            engineering_admission::{
                EngineeringAdmissionQuotaPatch, EngineeringAdmissionQuotaSnapshot,
            },
            engineering_assets::EngineeringAssetQuotaPatch,
            engineering_browse::EngineeringBrowseQuotaPatch,
            engineering_comparison::EngineeringComparisonQuotaPatch,
            engineering_mapping::EngineeringMappingQuotaPatch,
            engineering_publication::{
                EngineeringPublicationQuotaPatch, EngineeringPublicationQuotaSnapshot,
            },
            engineering_source::EngineeringSourceQuotaPatch,
            engineering_validator::{
                EngineeringValidatorQuotaPatch, EngineeringValidatorQuotaSnapshot,
            },
            ethernet_capture::{EthernetCaptureQuotaPatch, EthernetCaptureQuotaSnapshot},
            login_admission::{
                LoginAdmissionQuotaKey, LoginAdmissionQuotaPatch, LoginAdmissionQuotaSnapshot,
            },
            native_libraries::{NativeLibraryQuotaPatch, NativeLibraryQuotaSnapshot},
            northward_app_queue::NorthwardAppQueueSnapshot,
            northward_events::NorthwardEventsQuotaPatch,
            northward_queue::{NorthwardEventQueueQuotaPatch, NorthwardEventQueueQuotaSnapshot},
            session_admission::{
                SessionAdmissionQuotaKey, SessionAdmissionQuotaPatch, SessionAdmissionQuotaSnapshot,
            },
            southward_configuration::{
                SouthwardConfigurationQuotaPatch, SouthwardConfigurationQuotaSnapshot,
            },
            southward_materials::{SouthwardMaterialQuotaPatch, SouthwardMaterialQuotaSnapshot},
            southward_retained_state::{
                ChannelRetainedStateQuotaSnapshot, SouthwardRetainedStateQuotaPatch,
                SouthwardRetainedStateQuotaSnapshot,
            },
            web_http_ingress::{
                HttpIngressQuotaKey, HttpIngressQuotaPatch, HttpIngressQuotaSnapshot,
            },
            web_template_transport::{
                WebTemplateTransportQuotaKey, WebTemplateTransportQuotaPatch,
                WebTemplateTransportQuotaSnapshot,
            },
            web_template_workbook::{
                WebTemplateWorkbookQuotaKey, WebTemplateWorkbookQuotaPatch,
                WebTemplateWorkbookQuotaSnapshot,
            },
            web_tls::{
                WebTlsPemQuotaKey, WebTlsPemQuotaPatch, WebTlsPemQuotaSnapshot, WebTlsWorkQuotaKey,
                WebTlsWorkQuotaPatch, WebTlsWorkQuotaSnapshot,
            },
            web_ui_preparation::{
                WebUiPreparationQuotaKey, WebUiPreparationQuotaPatch, WebUiPreparationQuotaSnapshot,
            },
            web_ui_response::{
                WebUiResponseQuotaKey, WebUiResponseQuotaPatch, WebUiResponseQuotaSnapshot,
            },
            websocket_admission::{
                WebSocketAdmissionQuotaKey, WebSocketAdmissionQuotaPatch,
                WebSocketAdmissionQuotaSnapshot,
            },
            websocket_traffic::{
                WebSocketTrafficQuotaKey, WebSocketTrafficQuotaPatch, WebSocketTrafficQuotaSnapshot,
            },
            ExtensionStoreQuotaPatch, ExtensionStoreQuotaSnapshot, GatewayQuotaSnapshot,
            GlobalQuotaKey, GlobalQuotaResource, NorthwardEventsQuotaSnapshot, QuotaAmount,
            QuotaCatalog, QuotaChangeRequest, QuotaDelta, QuotaEdit, QuotaPolicyWitness,
            QuotaPreview,
        },
    },
    error::{rbac::RBACError, NGError, NGResult},
    ports::{
        quota_journal::QuotaIntentFamily,
        runtime_quotas::{QuotaApplyContext, RuntimeQuotas},
    },
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    settings::WebUiMode,
    web::input::RequestInput,
    PermChecker,
};
use serde::Serialize;
use std::future::Future;
use uuid::Uuid;

pub(super) mod alarms;
pub(crate) mod app_queue;
pub(super) mod changes;

/// Canonical gateway resource snapshot route under the system API.
pub(super) const PATH: &str = "/resource-quotas";
const CHANNEL_RETAINED_STATE: &str = "/channels/{id}/retained-state";
const APP_DELIVERY_QUEUE: &str = "/apps/{id}/delivery-queue";

struct PolicyRoutes {
    catalog: String,
    previews: String,
    changes: String,
    change: String,
    by_request: String,
}

impl PolicyRoutes {
    fn new(api_prefix: &str, suffix: &str) -> Self {
        let scope = format!("{api_prefix}{suffix}");
        Self {
            catalog: format!("{scope}/catalog"),
            previews: format!("{scope}/previews"),
            changes: format!("{scope}/changes"),
            change: format!("{scope}/changes/{{id}}"),
            by_request: format!("{scope}/changes/by-request/{{id}}"),
        }
    }
}

struct PolicyScope {
    suffix: &'static str,
    bind: fn(&mut ServiceConfig, PolicyRoutes),
}

impl PolicyScope {
    const fn of<P: LiveQuota>(suffix: &'static str) -> Self
    where
        QuotaEdit<P>: Decode,
        QuotaChangeRequest<P>: Decode,
    {
        Self {
            suffix,
            bind: configure_policy::<P>,
        }
    }
}

const POLICY_SCOPES: &[PolicyScope] = &[
    PolicyScope::of::<ExtensionStoreQuotaPatch>(""),
    PolicyScope::of::<NorthwardEventsQuotaPatch>("/northward-events"),
    PolicyScope::of::<NorthwardEventQueueQuotaPatch>("/northward-event-queue"),
    PolicyScope::of::<AppConfigurationQuotaPatch>("/northward-app-configuration"),
    PolicyScope::of::<SouthwardRetainedStateQuotaPatch>("/southward-retained-state"),
    PolicyScope::of::<SouthwardConfigurationQuotaPatch>("/southward-configuration"),
    PolicyScope::of::<SouthwardMaterialQuotaPatch>("/southward-materials"),
    PolicyScope::of::<EthernetCaptureQuotaPatch>("/ethernet-capture"),
    PolicyScope::of::<ControlAdmissionQuotaPatch>("/control-admission"),
    PolicyScope::of::<CapabilityAdmissionQuotaPatch>("/capability-admission"),
    PolicyScope::of::<NativeLibraryQuotaPatch>("/native-libraries"),
    PolicyScope::of::<EngineeringAdmissionQuotaPatch>("/engineering-admission"),
    PolicyScope::of::<EngineeringAssetQuotaPatch>("/engineering-assets"),
    PolicyScope::of::<EngineeringBrowseQuotaPatch>("/engineering-browse"),
    PolicyScope::of::<EngineeringComparisonQuotaPatch>("/engineering-comparison"),
    PolicyScope::of::<EngineeringMappingQuotaPatch>("/engineering-mapping"),
    PolicyScope::of::<EngineeringPublicationQuotaPatch>("/engineering-publication"),
    PolicyScope::of::<EngineeringSourceQuotaPatch>("/engineering-source"),
    PolicyScope::of::<EngineeringValidatorQuotaPatch>("/engineering-validator"),
    PolicyScope::of::<AuthAdmissionQuotaPatch>("/auth-admission"),
    PolicyScope::of::<HttpIngressQuotaPatch>("/http-ingress"),
    PolicyScope::of::<LoginAdmissionQuotaPatch>("/login-admission"),
    PolicyScope::of::<SessionAdmissionQuotaPatch>("/session-admission"),
    PolicyScope::of::<AuthorizationPolicyQuotaPatch>("/authorization-policy"),
    PolicyScope::of::<WebSocketAdmissionQuotaPatch>("/websocket-admission"),
    PolicyScope::of::<WebSocketTrafficQuotaPatch>("/websocket-traffic"),
    PolicyScope::of::<WebUiPreparationQuotaPatch>("/web-ui-preparation"),
    PolicyScope::of::<WebUiResponseQuotaPatch>("/web-ui-response"),
    PolicyScope::of::<WebTlsPemQuotaPatch>("/web-tls-pem"),
    PolicyScope::of::<WebTlsWorkQuotaPatch>("/web-tls-work"),
    PolicyScope::of::<WebTemplateTransportQuotaPatch>("/web-template-transport"),
    PolicyScope::of::<WebTemplateWorkbookQuotaPatch>("/web-template-workbook"),
];

/// Register each typed handler and its exact paths from the same finite scope table.
pub(super) fn configure_policy_routes(cfg: &mut ServiceConfig) {
    cfg.route(alarms::ARCHIVED_APPS, web::get().to(alarms::archived_apps));
    cfg.route(
        CHANNEL_RETAINED_STATE,
        web::get().to(channel_retained_state),
    );
    cfg.route(APP_DELIVERY_QUEUE, web::get().to(app_delivery_queue))
        .route(app_queue::CATALOG, web::get().to(app_queue::catalog))
        .route(
            app_queue::PREVIEWS,
            web::post().to(crate::response::handler::RetainedHandler(
                app_queue::preview,
            )),
        )
        .route(
            app_queue::CHANGES,
            web::post().to(crate::response::handler::RetainedHandler(app_queue::change)),
        )
        .route(app_queue::STATUS, web::get().to(app_queue::status))
        .route(app_queue::BY_REQUEST, web::get().to(app_queue::by_request));
    for scope in POLICY_SCOPES {
        (scope.bind)(cfg, PolicyRoutes::new("", scope.suffix));
    }
}

fn configure_policy<P: LiveQuota>(cfg: &mut ServiceConfig, routes: PolicyRoutes)
where
    QuotaEdit<P>: Decode,
    QuotaChangeRequest<P>: Decode,
{
    cfg.route(
        &routes.catalog,
        web::get().to(crate::response::handler::RetainedHandler(catalog::<P>)),
    )
    .route(
        &routes.previews,
        web::post().to(crate::response::handler::RetainedHandler(preview::<P>)),
    )
    .route(
        &routes.changes,
        web::post().to(crate::response::handler::RetainedHandler(
            changes::change::<P>,
        )),
    )
    .route(&routes.change, web::get().to(changes::status::<P>))
    .route(
        &routes.by_request,
        web::get().to(changes::find_by_request::<P>),
    );
}

/// Install the existing read, configure and audit rules for every typed scope.
pub(super) async fn register_policy_permissions(
    api_prefix: &str,
    checker: &dyn PermChecker,
) -> NGResult<(), RBACError> {
    for (method, path, permission) in [
        (
            Method::GET,
            alarms::ARCHIVED_APPS,
            app_queue::read_receipt_permission(),
        ),
        (
            Method::GET,
            app_queue::CATALOG,
            app_queue::read_receipt_permission(),
        ),
        (
            Method::POST,
            app_queue::PREVIEWS,
            app_queue::preview_permission(),
        ),
        (
            Method::POST,
            app_queue::CHANGES,
            app_queue::change_permission(),
        ),
        (
            Method::GET,
            app_queue::STATUS,
            app_queue::read_receipt_permission(),
        ),
        (
            Method::GET,
            app_queue::BY_REQUEST,
            app_queue::read_receipt_permission(),
        ),
    ] {
        checker
            .register(
                method,
                format!("{api_prefix}{path}"),
                Box::new(has_permission(permission)),
            )
            .await?;
    }
    for (path, subject_read) in [
        (CHANNEL_RETAINED_STATE, channel::read_permission()),
        (APP_DELIVERY_QUEUE, app::read_permission()),
    ] {
        checker
            .register(
                Method::GET,
                format!("{api_prefix}{path}"),
                Box::new(has_permission(Permission::All(vec![
                    read_permission(),
                    subject_read,
                ]))),
            )
            .await?;
    }
    for scope in POLICY_SCOPES {
        let routes = PolicyRoutes::new(api_prefix, scope.suffix);
        let rules: [(Method, String, Box<dyn PermRule>); 5] = [
            (
                Method::GET,
                routes.catalog,
                Box::new(has_permission(read_permission())),
            ),
            (
                Method::POST,
                routes.previews,
                Box::new(has_permission(configure_permission())),
            ),
            (
                Method::POST,
                routes.changes,
                Box::new(has_permission(configure_permission())),
            ),
            (
                Method::GET,
                routes.change,
                has_permission(configure_permission()).or(has_permission(audit_permission())),
            ),
            (
                Method::GET,
                routes.by_request,
                Box::new(has_permission(configure_permission())),
            ),
        ];
        for (method, path, rule) in rules {
            checker.register(method, path, rule).await?;
        }
    }
    Ok(())
}

fn read_permission() -> Permission {
    Permission::Any(vec![
        Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
        Permission::Scope("resource-quota:read".into()),
    ])
}

/// The current administrator or explicitly delegated configuration permission.
pub(super) fn configure_permission() -> Permission {
    Permission::Any(vec![
        Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
        Permission::Scope("resource-quota:configure".into()),
    ])
}

/// The current administrator or explicitly delegated audit permission.
pub(super) fn audit_permission() -> Permission {
    Permission::Any(vec![
        Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
        Permission::Scope("resource-quota:audit-read".into()),
    ])
}

/// Read one bounded view using the original management request owner.
pub(super) async fn snapshot(
    arrival: RequestArrival,
    state: web::Data<ManagementServices>,
    context: RequestContext,
) -> WebResult<RequestInput<WebResult<WebResponse<GatewayQuotaSnapshot>>>> {
    context.principal.ok_or(WebError::Unauthorized)?;
    let request = arrival.fixed(())?;
    Ok(arrival
        .run_input(request, move |(), _| async move {
            Ok(WebResponse::ok(
                state.runtime_quotas.resource_quota_snapshot().await,
            ))
        })
        .await)
}

/// Sample one already selected channel without scanning runtime topology or loading driver configuration.
async fn channel_retained_state(
    path: ValidatedPath<PathId>,
    state: web::Data<ManagementServices>,
    context: RequestContext,
) -> WebResult<WebResponse<Option<ChannelRetainedStateQuotaSnapshot>>> {
    context.principal.ok_or(WebError::Unauthorized)?;
    if path.id <= 0 {
        return Err(WebError::BadRequest("Channel ID must be positive".into()));
    }
    Ok(WebResponse::ok(
        state.runtime_quotas.channel_retained_state_quota(path.id),
    ))
}

/// Read one installed application's original queues without materializing app configuration.
async fn app_delivery_queue(
    path: ValidatedPath<PathId>,
    state: web::Data<ManagementServices>,
    context: RequestContext,
) -> WebResult<WebResponse<Option<NorthwardAppQueueSnapshot>>> {
    context.principal.ok_or(WebError::Unauthorized)?;
    if path.id <= 0 {
        return Err(WebError::BadRequest("App ID must be positive".into()));
    }
    Ok(WebResponse::ok(
        state.runtime_quotas.northward_app_queue_quota(path.id),
    ))
}

/// Read the selected TOML and its overlay on the original bounded HTTP work owner.
pub(super) async fn catalog<P: LiveQuota>(
    arrival: RequestArrival,
    context: RequestContext,
    state: web::Data<ManagementServices>,
    settings_read: web::Data<SettingsRead>,
) -> WebResult<RequestInput<WebResult<WebResponse<QuotaCatalog<P::Key>>>>> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let native = arrival.clone();
    let request = arrival.fixed(())?;
    Ok(arrival
        .run_input(request, move |(), witness| async move {
            native.reserve_quota_source(&witness)?;
            let settings = settings_read.current()?.clone();
            let configuration = native
                .blocking(witness, settings, |settings| {
                    quota_file::configuration::<P>(&settings).map_err(WebError::from)
                })
                .await?;
            let decision = state
                .authentication
                .authorize(
                    principal.user_id,
                    principal.credential_generation,
                    &configure_permission(),
                )
                .await?;
            let writer_availability = if decision.allowed {
                Some(state.read_quota_changes()?.writer_availability().await?)
            } else {
                None
            };
            let scope_permission = match P::RESOURCE {
                GlobalQuotaResource::SouthwardRetainedState => Some(channel::read_permission()),
                GlobalQuotaResource::NorthwardAppConfiguration => Some(app::read_permission()),
                _ => None,
            };
            let scope_read = match scope_permission {
                Some(permission) => Some(
                    state
                        .authentication
                        .authorize(
                            principal.user_id,
                            principal.credential_generation,
                            &permission,
                        )
                        .await?
                        .allowed,
                ),
                None => None,
            };
            Ok(WebResponse::ok(QuotaCatalog {
                configuration,
                can_configure: decision.allowed,
                can_read_channels: scope_read
                    .filter(|_| P::RESOURCE == GlobalQuotaResource::SouthwardRetainedState),
                can_read_apps: scope_read
                    .filter(|_| P::RESOURCE == GlobalQuotaResource::NorthwardAppConfiguration),
                writer_availability,
            }))
        })
        .await
        .map(|result| {
            if result.is_ok() {
                arrival.observe_quota_source_handoff();
            }
            result
        }))
}

/// Compare the file CAS and runtime CAS without publishing a new policy.
pub(super) async fn preview<P: LiveQuota>(
    arrival: RequestArrival,
    context: RequestContext,
    state: web::Data<ManagementServices>,
    settings_read: web::Data<SettingsRead>,
    request: RequestJson<QuotaEdit<P>>,
) -> RequestInput<WebResult<WebResponse<QuotaPreview<P::Key, P::Sample>>>> {
    let request = request.into_inner();
    let Some(principal) = context.principal else {
        return request.map(|_| Err(WebError::Unauthorized));
    };
    let native = arrival.clone();
    arrival
        .run_input(request, move |edit, witness| async move {
            changes::current_grant(
                state.authentication.as_ref(),
                &principal,
                &configure_permission(),
            )
            .await?;
            let settings = settings_read.current()?.clone();
            native.reserve_quota_source(&witness)?;
            let expected = edit.expected_source_hash;
            let patch = edit.patch;
            let proposed = native
                .blocking(
                    witness,
                    (settings, expected),
                    move |(settings, expected)| {
                        quota_file::preview(&settings, expected.as_deref(), patch)
                            .map_err(WebError::from)
                    },
                )
                .await?;
            let running = P::preview_sample(state.runtime_quotas.as_ref()).await?;
            P::facts(&running).verify(edit.expected_owner_id, edit.expected_policy_revision)?;
            let QuotaPolicyPreview { current, desired } = proposed;
            if !P::has_policy(&running, &current) {
                return Err(WebError::Conflict(
                    "Configured resource policy differs from the running owner".into(),
                ));
            }
            P::validate_live_capacity(state.runtime_quotas.as_ref(), &desired)?;
            let usage = P::project(&running, &desired);
            let delta = patch
                .entries()
                .map(|(key, desired)| QuotaDelta {
                    key,
                    configured: key.configured(&current),
                    effective: P::effective(key, &running),
                    desired,
                    effect_mode: key.effect(),
                })
                .collect();
            Ok(WebResponse::ok(QuotaPreview {
                delta,
                would_drain: usage.would_drain(),
                projected_pending_available: usage.pending.map(ProjectedUse::available),
                projected_bytes_available: usage.bytes.map(ProjectedUse::available),
                projected_execution_available: usage.execution.map(ProjectedUse::available),
                projected_preflight_available: usage.preflight.map(ProjectedUse::available),
                projected_preflight_bytes_available: usage
                    .preflight_bytes
                    .map(ProjectedUse::available),
                requires_queue_drain: usage.requires_queue_drain,
                requires_process_restart: P::REQUIRES_PROCESS_RESTART
                    && !P::has_policy(&running, &desired),
                running,
            }))
        })
        .await
}

/// Readback and publication on the real gateway quota owners.
pub(super) trait LiveQuota: QuotaIntentFamily {
    type Sample: Serialize + Send + Sync;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample>;

    /// Include any bounded persistent occupancy read needed for an impact preview.
    fn preview_sample(
        gateway: &dyn RuntimeQuotas,
    ) -> impl Future<Output = NGResult<Self::Sample>> + Send {
        std::future::ready(Self::sample(gateway))
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts;

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount;

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection;

    fn validate_live_capacity(
        _gateway: &dyn RuntimeQuotas,
        _desired: &Self::Values,
    ) -> NGResult<()> {
        Ok(())
    }

    fn publish(
        _gateway: &dyn RuntimeQuotas,
        _expected: QuotaPolicyWitness,
        _desired: Self::Values,
        _context: QuotaApplyContext,
    ) -> impl Future<Output = NGResult<u64>> + Send {
        std::future::ready(Err(NGError::InvalidStateError(
            "This resource is only activated by verified process startup".into(),
        )))
    }

    fn has_policy(sample: &Self::Sample, policy: &Self::Values) -> bool {
        Self::Key::ALL
            .iter()
            .all(|&key| Self::effective(key, sample) == key.configured(policy))
    }
}

pub(super) struct QuotaOwnerFacts {
    pub(super) witness: QuotaPolicyWitness,
    pub(super) accepting: bool,
}

impl QuotaOwnerFacts {
    pub(super) fn verify(&self, owner: Uuid, revision: QuotaAmount) -> WebResult<()> {
        if !self.has_version(owner, revision) {
            return Err(WebError::Conflict(
                "Resource quota owner or policy changed".into(),
            ));
        }
        if !self.accepting {
            return Err(WebError::ServiceUnavailable);
        }
        Ok(())
    }

    pub(super) fn has_version(&self, owner: Uuid, revision: QuotaAmount) -> bool {
        self.witness.owner_id == owner && self.witness.policy_revision == revision
    }
}

#[derive(Default)]
pub(super) struct QuotaProjection {
    pending: Option<ProjectedUse>,
    bytes: Option<ProjectedUse>,
    execution: Option<ProjectedUse>,
    preflight: Option<ProjectedUse>,
    preflight_bytes: Option<ProjectedUse>,
    requires_queue_drain: bool,
}

impl QuotaProjection {
    fn would_drain(&self) -> bool {
        [
            self.pending,
            self.bytes,
            self.execution,
            self.preflight,
            self.preflight_bytes,
        ]
        .into_iter()
        .flatten()
        .any(ProjectedUse::draining)
    }
}

#[derive(Clone, Copy)]
struct ProjectedUse {
    limit: u64,
    used: u64,
}

impl ProjectedUse {
    fn new(used: QuotaAmount, desired: usize) -> Self {
        Self {
            limit: QuotaAmount::from(desired).0,
            used: used.0,
        }
    }

    fn draining(self) -> bool {
        self.used > self.limit
    }

    fn available(self) -> QuotaAmount {
        QuotaAmount(self.limit.saturating_sub(self.used))
    }
}

impl LiveQuota for ExtensionStoreQuotaPatch {
    type Sample = ExtensionStoreQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway.extension_store_quota()
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            pending: Some(ProjectedUse::new(sample.pending.used, desired.max_pending)),
            bytes: Some(ProjectedUse::new(sample.bytes.used, desired.max_bytes)),
            ..Default::default()
        }
    }

    async fn publish(
        gateway: &dyn RuntimeQuotas,
        expected: QuotaPolicyWitness,
        desired: Self::Values,
        context: QuotaApplyContext,
    ) -> NGResult<u64> {
        context.check()?;
        gateway.publish_extension_store_quota(
            expected.owner_id,
            expected.policy_revision.0,
            desired,
        )
    }
}

impl LiveQuota for NorthwardEventsQuotaPatch {
    type Sample = NorthwardEventsQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        Ok(gateway.northward_events_quota())
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            pending: Some(ProjectedUse::new(sample.pending.used, desired.max_pending)),
            bytes: Some(ProjectedUse::new(sample.bytes.used, desired.max_bytes)),
            execution: Some(ProjectedUse::new(
                sample.execution.used,
                desired.max_in_flight,
            )),
            ..Default::default()
        }
    }

    async fn publish(
        gateway: &dyn RuntimeQuotas,
        expected: QuotaPolicyWitness,
        desired: Self::Values,
        context: QuotaApplyContext,
    ) -> NGResult<u64> {
        context.check()?;
        gateway.publish_northward_events_quota(
            expected.owner_id,
            expected.policy_revision.0,
            desired,
        )
    }
}

impl LiveQuota for NorthwardEventQueueQuotaPatch {
    type Sample = NorthwardEventQueueQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        Ok(gateway.northward_event_queue_quota())
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(_key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        sample.limit
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            pending: Some(ProjectedUse::new(sample.used, desired.0)),
            requires_queue_drain: sample.limit != desired.0.into()
                && (sample.accepted_events.0 != 0 || sample.executing_events.0 != 0),
            ..Default::default()
        }
    }

    async fn publish(
        gateway: &dyn RuntimeQuotas,
        expected: QuotaPolicyWitness,
        desired: Self::Values,
        context: QuotaApplyContext,
    ) -> NGResult<u64> {
        gateway
            .publish_northward_event_queue_quota(expected, desired, context)
            .await
    }
}

impl LiveQuota for AppConfigurationQuotaPatch {
    type Sample = AppConfigurationQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        Ok(gateway.northward_app_configuration_quota())
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            pending: Some(ProjectedUse::new(sample.pending.used, desired.max_pending)),
            ..Default::default()
        }
    }
}

impl LiveQuota for SouthwardRetainedStateQuotaPatch {
    type Sample = SouthwardRetainedStateQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        Ok(gateway.southward_retained_state_quota())
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn has_policy(sample: &Self::Sample, policy: &Self::Values) -> bool {
        sample.has_policy(policy)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            bytes: Some(ProjectedUse::new(
                sample.retained.used,
                desired.max_state_bytes,
            )),
            ..Default::default()
        }
    }

    async fn publish(
        gateway: &dyn RuntimeQuotas,
        expected: QuotaPolicyWitness,
        desired: Self::Values,
        context: QuotaApplyContext,
    ) -> NGResult<u64> {
        context.check()?;
        gateway.publish_southward_retained_state_quota(expected, desired)
    }
}

impl LiveQuota for SouthwardConfigurationQuotaPatch {
    type Sample = SouthwardConfigurationQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway.southward_configuration_quota()
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            pending: Some(ProjectedUse::new(sample.pending.used, desired.max_pending)),
            bytes: Some(ProjectedUse::new(
                sample.bytes.used,
                desired.max_pending_bytes,
            )),
            ..Default::default()
        }
    }
}

impl LiveQuota for SouthwardMaterialQuotaPatch {
    type Sample = SouthwardMaterialQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        Ok(gateway.southward_materials_quota())
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            pending: Some(ProjectedUse::new(
                sample.compilations.used,
                desired.max_compiling,
            )),
            bytes: Some(ProjectedUse::new(sample.bytes.used, desired.max_bytes)),
            ..Default::default()
        }
    }
}

impl LiveQuota for EthernetCaptureQuotaPatch {
    type Sample = EthernetCaptureQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway.ethernet_capture_quota()
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            pending: Some(ProjectedUse::new(
                sample.interfaces.used,
                desired.max_interfaces,
            )),
            bytes: Some(ProjectedUse::new(sample.bytes.used, desired.max_bytes)),
            ..Default::default()
        }
    }
}

impl LiveQuota for ControlAdmissionQuotaPatch {
    type Sample = ControlAdmissionQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        Ok(gateway.control_admission_quota())
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn has_policy(sample: &Self::Sample, policy: &Self::Values) -> bool {
        sample.has_policy(policy)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            pending: Some(ProjectedUse::new(sample.pending.used, desired.max_pending)),
            bytes: Some(ProjectedUse::new(
                sample.bytes.used,
                desired.max_pending_bytes,
            )),
            preflight: Some(ProjectedUse::new(
                sample.preflight.used,
                desired.max_preflight,
            )),
            preflight_bytes: Some(ProjectedUse::new(
                sample.preflight_bytes.used,
                desired.max_preflight_bytes,
            )),
            ..Default::default()
        }
    }

    fn validate_live_capacity(gateway: &dyn RuntimeQuotas, desired: &Self::Values) -> NGResult<()> {
        gateway.validate_control_admission_capacity(*desired)
    }

    async fn publish(
        gateway: &dyn RuntimeQuotas,
        expected: QuotaPolicyWitness,
        desired: Self::Values,
        context: QuotaApplyContext,
    ) -> NGResult<u64> {
        gateway
            .publish_control_admission_quota(expected, desired, context)
            .await
    }
}

impl LiveQuota for NativeLibraryQuotaPatch {
    type Sample = NativeLibraryQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway.native_library_quota()
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            pending: Some(ProjectedUse::new(sample.images.used, desired.max_images)),
            bytes: Some(ProjectedUse {
                used: sample.bytes.used.0,
                limit: desired.max_total_bytes,
            }),
            execution: Some(ProjectedUse::new(
                sample.loads.used,
                desired.max_concurrent_loads,
            )),
            ..Default::default()
        }
    }
}

impl LiveQuota for EngineeringAdmissionQuotaPatch {
    type Sample = EngineeringAdmissionQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway.engineering_admission_quota()
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            pending: Some(ProjectedUse::new(sample.jobs.used, desired.max_jobs)),
            bytes: Some(ProjectedUse::new(
                sample.model_bytes.used,
                desired.model_pool_bytes,
            )),
            execution: Some(ProjectedUse::new(
                sample.cached_models.used,
                desired.max_cached_models,
            )),
            ..Default::default()
        }
    }
}

impl LiveQuota for EngineeringAssetQuotaPatch {
    type Sample = EngineeringAdmissionQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway.engineering_admission_quota()
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            accepting: sample.asset_store_available,
            ..EngineeringAdmissionQuotaPatch::facts(sample)
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            pending: sample
                .stored_assets
                .map(|use_| ProjectedUse::new(use_.used, desired.max_assets)),
            bytes: sample.stored_asset_bytes.map(|use_| ProjectedUse {
                used: use_.used.0,
                limit: desired.max_asset_bytes,
            }),
            ..Default::default()
        }
    }
}

impl LiveQuota for EngineeringBrowseQuotaPatch {
    type Sample = EngineeringAdmissionQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway.engineering_admission_quota()
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        EngineeringAdmissionQuotaPatch::facts(sample)
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for EngineeringComparisonQuotaPatch {
    type Sample = EngineeringAdmissionQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway.engineering_admission_quota()
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        EngineeringAdmissionQuotaPatch::facts(sample)
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for EngineeringMappingQuotaPatch {
    type Sample = EngineeringAdmissionQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway.engineering_admission_quota()
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        EngineeringAdmissionQuotaPatch::facts(sample)
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for EngineeringPublicationQuotaPatch {
    type Sample = EngineeringPublicationQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        Ok(gateway.engineering_publication_quota())
    }

    async fn preview_sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        let mut sample = gateway.engineering_publication_quota();
        sample.storage = Some(
            gateway
                .engineering_publication_usage()
                .await
                .ok_or(NGError::ServiceUnavailable)?,
        );
        Ok(sample)
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        let Some(storage) = &sample.storage else {
            return QuotaProjection::default();
        };
        QuotaProjection {
            pending: Some(ProjectedUse::new(
                storage.used_count,
                desired.max_publications,
            )),
            bytes: Some(ProjectedUse {
                used: storage.used_bytes.0,
                limit: desired.max_publication_bytes,
            }),
            ..Default::default()
        }
    }
}

impl LiveQuota for EngineeringSourceQuotaPatch {
    type Sample = EngineeringAdmissionQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway.engineering_admission_quota()
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        EngineeringAdmissionQuotaPatch::facts(sample)
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for EngineeringValidatorQuotaPatch {
    type Sample = EngineeringValidatorQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        Ok(gateway.engineering_validator_quota())
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for AuthAdmissionQuotaPatch {
    type Sample = AuthAdmissionQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        Ok(gateway.auth_admission_quota())
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: Self::Key, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(sample: &Self::Sample, desired: &Self::Values) -> QuotaProjection {
        QuotaProjection {
            pending: Some(ProjectedUse::new(sample.requests.used, desired.max_pending)),
            execution: Some(ProjectedUse::new(
                sample.crypto.used,
                desired.max_crypto_workers,
            )),
            ..Default::default()
        }
    }

    fn validate_live_capacity(gateway: &dyn RuntimeQuotas, desired: &Self::Values) -> NGResult<()> {
        gateway.validate_auth_admission_capacity(desired.max_pending)
    }
}

impl LiveQuota for HttpIngressQuotaPatch {
    type Sample = HttpIngressQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway
            .http_ingress_quota()
            .ok_or(NGError::ServiceUnavailable)
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: HttpIngressQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for LoginAdmissionQuotaPatch {
    type Sample = LoginAdmissionQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway
            .login_admission_quota()
            .ok_or(NGError::ServiceUnavailable)
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: LoginAdmissionQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for SessionAdmissionQuotaPatch {
    type Sample = SessionAdmissionQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        Ok(gateway.session_admission_quota())
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: SessionAdmissionQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for AuthorizationPolicyQuotaPatch {
    type Sample = AuthorizationPolicyQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway
            .authorization_policy_quota()
            .ok_or(NGError::ServiceUnavailable)
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: AuthorizationPolicyQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }

    fn validate_live_capacity(gateway: &dyn RuntimeQuotas, desired: &Self::Values) -> NGResult<()> {
        let active = Self::sample(gateway)?;
        if active.entries.used.0 > QuotaAmount::from(desired.max_policy_entries).0
            || active.input_bytes.used.0 > QuotaAmount::from(desired.max_policy_bytes).0
        {
            return Err(NGError::ConfigurationError(
                "The proposed startup capacity must fit the committed authorization graph".into(),
            ));
        }
        Ok(())
    }
}

impl LiveQuota for WebSocketAdmissionQuotaPatch {
    type Sample = WebSocketAdmissionQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway
            .websocket_admission_quota()
            .ok_or(NGError::ServiceUnavailable)
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: WebSocketAdmissionQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for WebSocketTrafficQuotaPatch {
    type Sample = WebSocketTrafficQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway
            .websocket_traffic_quota()
            .ok_or(NGError::ServiceUnavailable)
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: WebSocketTrafficQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for WebUiPreparationQuotaPatch {
    type Sample = WebUiPreparationQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway
            .web_ui_preparation_quota()
            .ok_or(NGError::ServiceUnavailable)
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: WebUiPreparationQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }

    fn validate_live_capacity(gateway: &dyn RuntimeQuotas, desired: &Self::Values) -> NGResult<()> {
        let active = Self::sample(gateway)?;
        if active.files.used.0 > desired.max_files as u64
            || active.content_bytes.used.0 > desired.max_content_bytes
            || active.largest_asset_bytes.0 > desired.max_asset_bytes
            || active.largest_path_bytes.0 > desired.max_path_bytes as u64
            || active.deepest_path.0 > desired.max_depth as u64
            || active
                .manifest_bytes
                .is_some_and(|bytes| bytes.0 > desired.max_manifest_bytes as u64)
            || (active.source_mode == WebUiMode::Filesystem
                && active.content_bytes.used.0 > desired.max_retained_bytes as u64)
        {
            return Err(NGError::ConfigurationError(
                "The startup limits must fit the original verified UI source".into(),
            ));
        }
        Ok(())
    }
}

impl LiveQuota for WebUiResponseQuotaPatch {
    type Sample = WebUiResponseQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway
            .web_ui_response_quota()
            .ok_or(NGError::ServiceUnavailable)
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: WebUiResponseQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }

    fn validate_live_capacity(gateway: &dyn RuntimeQuotas, desired: &Self::Values) -> NGResult<()> {
        let active = Self::sample(gateway)?;
        let path = desired.max_request_path_bytes as u64;
        if path < active.max_request_path_bytes.0 && path < active.min_asset_request_path_bytes.0 {
            return Err(NGError::ConfigurationError(
                "The proposed request path limit excludes a verified Web UI asset".into(),
            ));
        }
        Ok(())
    }
}

impl LiveQuota for WebTlsPemQuotaPatch {
    type Sample = WebTlsPemQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway
            .web_tls_quota()
            .map(|sample| sample.pem)
            .ok_or(NGError::ServiceUnavailable)
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: WebTlsPemQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }

    fn validate_live_capacity(gateway: &dyn RuntimeQuotas, desired: &Self::Values) -> NGResult<()> {
        if !Self::sample(gateway)?.footprint.fits(desired.pem) {
            return Err(NGError::ConfigurationError(
                "The proposed limits must fit the currently compiled Web TLS identity material"
                    .into(),
            ));
        }
        Ok(())
    }
}

impl LiveQuota for WebTlsWorkQuotaPatch {
    type Sample = WebTlsWorkQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway
            .web_tls_quota()
            .map(|sample| sample.work)
            .ok_or(NGError::ServiceUnavailable)
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: WebTlsWorkQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for WebTemplateTransportQuotaPatch {
    type Sample = WebTemplateTransportQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway
            .web_template_transport_quota()
            .ok_or(NGError::ServiceUnavailable)
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: WebTemplateTransportQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        key.running(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for WebTemplateWorkbookQuotaPatch {
    type Sample = WebTemplateWorkbookQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        gateway
            .web_template_workbook_quota()
            .ok_or(NGError::ServiceUnavailable)
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: WebTemplateWorkbookQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        sample.installed(key)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}

impl LiveQuota for CapabilityAdmissionQuotaPatch {
    type Sample = CapabilityAdmissionQuotaSnapshot;

    fn sample(gateway: &dyn RuntimeQuotas) -> NGResult<Self::Sample> {
        Ok(gateway.capability_admission_quota())
    }

    fn facts(sample: &Self::Sample) -> QuotaOwnerFacts {
        QuotaOwnerFacts {
            witness: QuotaPolicyWitness {
                owner_id: sample.owner_id,
                policy_revision: sample.policy_revision,
            },
            accepting: sample.accepting,
        }
    }

    fn effective(key: CapabilityAdmissionQuotaKey, sample: &Self::Sample) -> QuotaAmount {
        key.installed(sample)
    }

    fn project(_sample: &Self::Sample, _desired: &Self::Values) -> QuotaProjection {
        QuotaProjection::default()
    }
}
