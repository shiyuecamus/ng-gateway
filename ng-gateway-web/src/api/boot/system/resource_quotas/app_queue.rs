//! Application queue review over the original SQLite and runtime owners.

use super::{changes, configure_permission, read_permission};
use crate::{
    api::boot::app,
    extractors::ValidatedPath,
    ingress::{input_error, RequestArrival, RequestJson},
    middleware::RequestContext,
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::web;
use ng_gateway_contracts::management::{
    app_queue::{
        AppQueueChangeRequest, AppQueueChangeView, AppQueueEditRequest, AppQueueEditView,
        AppQueueOwnerView, AppQueuePatchView, AppQueuePhaseView, AppQueueReceiptView, DropPolicy,
    },
    connection::DecimalU64,
};
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, Permission},
    domain::{
        common::PathId,
        resource_quota::{
            northward_app_queue::{
                AppQueueQuotaCatalog, AppQueueQuotaChangeRequest, AppQueueQuotaEdit,
                AppQueueQuotaPatch, AppQueueQuotaPhase, AppQueueQuotaPreview, AppQueueQuotaReceipt,
            },
            QuotaAmount,
        },
    },
    enums::common::EntityType,
    ports::{
        app::{AppQueueKey, AppQueueScope, AppQueueStatus},
        runtime_quotas::QuotaPublicationGrant,
    },
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    web::input::RequestInput,
};
use ng_gateway_models::change::Patch;
use ng_gateway_sdk::northward::types::DropPolicy as RuntimeDropPolicy;
use uuid::Uuid;

pub(super) const CATALOG: &str = "/apps/{id}/delivery-queue/catalog";
pub(super) const PREVIEWS: &str = "/apps/{id}/delivery-queue/previews";
pub(super) const CHANGES: &str = "/apps/{id}/delivery-queue/changes";
pub(super) const STATUS: &str = "/apps/{id}/delivery-queue/changes/{operation}";
pub(super) const BY_REQUEST: &str = "/apps/{id}/delivery-queue/changes/by-request/{request}";

pub(super) fn change_permission() -> Permission {
    Permission::All(vec![preview_permission(), scope_activation_permission()])
}

fn scope_activation_permission() -> Permission {
    Permission::Any(vec![
        Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
        Permission::Scope("resource-quota:apply-scope".into()),
    ])
}

pub(in crate::api::boot) async fn initial_policy_grant(
    state: &ManagementServices,
    principal: &AuthenticatedPrincipal,
) -> WebResult<QuotaPublicationGrant> {
    let permission = Permission::All(vec![
        read_permission(),
        configure_permission(),
        app::read_permission(),
        app::create_permission(),
        scope_activation_permission(),
    ]);
    changes::current_grant(state.authentication.as_ref(), principal, &permission).await
}

pub(super) fn read_receipt_permission() -> Permission {
    Permission::All(vec![read_permission(), app::read_permission()])
}

/// Reviewing an app queue change requires both scope authority and app authority.
pub(super) fn preview_permission() -> Permission {
    Permission::All(vec![
        read_permission(),
        app::read_permission(),
        configure_permission(),
        app::write_permission(),
    ])
}

/// Read the editable source independently of the current installed actor.
pub(super) async fn catalog(
    path: ValidatedPath<PathId>,
    context: RequestContext,
    state: web::Data<ManagementServices>,
) -> WebResult<WebResponse<AppQueueQuotaCatalog>> {
    if path.id <= 0 {
        return Err(WebError::BadRequest("App ID must be positive".into()));
    }
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let authority = state.authentication.as_ref();
    let can_preview = authority
        .authorize(
            principal.user_id,
            principal.credential_generation,
            &preview_permission(),
        )
        .await?
        .allowed;
    let can_change = can_preview
        && authority
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &change_permission(),
            )
            .await?
            .allowed;
    let source = state
        .app_queue_reader()?
        .source(path.id)
        .await?
        .ok_or_else(|| WebError::NotFound(EntityType::App.to_string()))?;
    Ok(WebResponse::ok(AppQueueQuotaCatalog {
        app_id: source.app_id,
        desired_revision: source.desired_revision,
        applied_revision: source.applied_revision,
        configuration_state: source.state,
        configured: source.policy.into(),
        can_preview,
        can_change,
    }))
}

/// Compare the stored revision and validate changes without publishing an application.
pub(super) async fn preview(
    path: ValidatedPath<PathId>,
    input: RequestJson<AppQueueEditRequest>,
    arrival: RequestArrival,
    context: RequestContext,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<AppQueueQuotaPreview>>> {
    let input = input.into_inner();
    let app_id = path.id;
    if app_id <= 0 {
        return input.map(|_| Err(WebError::BadRequest("App ID must be positive".into())));
    }
    let Some(principal) = context.principal else {
        return input.map(|_| Err(WebError::Unauthorized));
    };
    arrival
        .run_input(input, move |edit, witness| async move {
            let grant = changes::current_grant(
                state.authentication.as_ref(),
                &principal,
                &preview_permission(),
            )
            .await?;
            witness.check().map_err(input_error)?;
            let current = state
                .app_queue_reader()?
                .source(app_id)
                .await?
                .ok_or_else(|| WebError::NotFound(EntityType::App.to_string()))?;
            let runtime = state.runtime_quotas.northward_app_queue_quota(app_id);
            if runtime
                .as_ref()
                .is_some_and(|value| value.configuration_revision.0 > current.desired_revision.0)
            {
                return Err(WebError::Conflict(
                    "The app advanced while preparing the preview".into(),
                ));
            }
            grant.check()?;
            Ok(WebResponse::ok(
                current.preview(policy_edit(edit), runtime)?,
            ))
        })
        .await
}

/// Commit one scoped edit through the original bounded app configuration worker.
pub(super) async fn change(
    path: ValidatedPath<PathId>,
    input: RequestJson<AppQueueChangeRequest>,
    arrival: RequestArrival,
    context: RequestContext,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<AppQueueChangeView>>> {
    let input = input.into_inner();
    let app_id = path.id;
    if let Err(error) = valid_scope(app_id, input.request_id) {
        return input.map(|_| Err(error));
    }
    let Some(principal) = context.principal else {
        return input.map(|_| Err(WebError::Unauthorized));
    };
    arrival
        .run_input(input, move |request, witness| async move {
            let grant = changes::current_grant(
                state.authentication.as_ref(),
                &principal,
                &change_permission(),
            )
            .await?;
            let request_id = request.request_id;
            let request = AppQueueQuotaChangeRequest {
                request_id,
                edit: policy_edit(request.edit),
            };
            state
                .app_commands
                .change_app_queue_quota(app_id, principal.user_id, witness.map(|()| request), grant)
                .await
                .into_parts()
                .value?;
            let _grant = changes::current_grant(
                state.authentication.as_ref(),
                &principal,
                &read_receipt_permission(),
            )
            .await?;
            let record = state
                .app_queue_reader()?
                .status(
                    AppQueueScope {
                        app_id,
                        actor_id: principal.user_id,
                    },
                    AppQueueKey::Request(request_id),
                )
                .await?
                .ok_or(WebError::ServiceUnavailable)?;
            Ok(WebResponse::ok(change_view(&state, record)))
        })
        .await
}

/// Find the original request after an HTTP result was lost.
pub(super) async fn by_request(
    path: web::Path<(i32, Uuid)>,
    context: RequestContext,
    state: web::Data<ManagementServices>,
) -> WebResult<WebResponse<Option<AppQueueChangeView>>> {
    let (app_id, request_id) = path.into_inner();
    valid_scope(app_id, request_id)?;
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let status = state
        .app_queue_reader()?
        .status(
            AppQueueScope {
                app_id,
                actor_id: principal.user_id,
            },
            AppQueueKey::Request(request_id),
        )
        .await?
        .map(|record| change_view(&state, record));
    Ok(WebResponse::ok(status))
}

/// Read a known operation in its original app and caller namespace.
pub(super) async fn status(
    path: web::Path<(i32, Uuid)>,
    context: RequestContext,
    state: web::Data<ManagementServices>,
) -> WebResult<WebResponse<AppQueueChangeView>> {
    let (app_id, operation_id) = path.into_inner();
    valid_scope(app_id, operation_id)?;
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let record = state
        .app_queue_reader()?
        .status(
            AppQueueScope {
                app_id,
                actor_id: principal.user_id,
            },
            AppQueueKey::Operation(operation_id),
        )
        .await?
        .ok_or_else(|| WebError::NotFound("App queue change".into()))?;
    Ok(WebResponse::ok(change_view(&state, record)))
}

fn change_view(state: &ManagementServices, status: AppQueueStatus) -> AppQueueChangeView {
    let receipt = status.receipt;
    let running = status.current.and_then(|source| {
        state.runtime_quotas.northward_app_queue_policy_witness(
            source.app_id,
            receipt.desired_revision,
            source.policy,
        )
    });
    AppQueueChangeView {
        receipt: receipt_view(receipt),
        running: running.map(|value| AppQueueOwnerView {
            owner_id: value.owner_id,
            policy_revision: DecimalU64(value.policy_revision.0),
        }),
    }
}

// Translate only at the HTTP boundary. The repository keeps its original intent codec.
fn policy_edit(edit: AppQueueEditRequest) -> AppQueueQuotaEdit {
    let patch = edit.patch;
    AppQueueQuotaEdit {
        expected_revision: QuotaAmount(edit.expected_revision.0),
        patch: AppQueueQuotaPatch {
            capacity: edited(patch.capacity).map(|amount| QuotaAmount(amount.0)),
            drop_policy: edited(patch.drop_policy).map(|policy| match policy {
                DropPolicy::Discard => RuntimeDropPolicy::Discard,
                DropPolicy::Block => RuntimeDropPolicy::Block,
            }),
            block_duration: edited(patch.block_duration).map(|amount| QuotaAmount(amount.0)),
            buffer_enabled: edited(patch.buffer_enabled),
            buffer_capacity: edited(patch.buffer_capacity).map(|amount| QuotaAmount(amount.0)),
            buffer_expire_ms: edited(patch.buffer_expire_ms).map(|amount| QuotaAmount(amount.0)),
            latest_capacity: edited(patch.latest_capacity).map(|amount| QuotaAmount(amount.0)),
            latest_max_bytes: edited(patch.latest_max_bytes).map(|amount| QuotaAmount(amount.0)),
            delivery_max_in_flight: edited(patch.delivery_max_in_flight)
                .map(|amount| QuotaAmount(amount.0)),
            delivery_max_payload_bytes: edited(patch.delivery_max_payload_bytes)
                .map(|amount| QuotaAmount(amount.0)),
            delivery_timeout_ms: edited(patch.delivery_timeout_ms)
                .map(|amount| QuotaAmount(amount.0)),
            delivery_retry_ms: edited(patch.delivery_retry_ms).map(|amount| QuotaAmount(amount.0)),
            reply_capacity: edited(patch.reply_capacity).map(|amount| QuotaAmount(amount.0)),
            reply_max_bytes: edited(patch.reply_max_bytes).map(|amount| QuotaAmount(amount.0)),
            reply_max_in_flight: edited(patch.reply_max_in_flight)
                .map(|amount| QuotaAmount(amount.0)),
        },
    }
}

fn edited<T>(value: Patch<T>) -> Option<T> {
    match value {
        Patch::Keep => None,
        Patch::Set(value) => Some(value),
    }
}

fn receipt_view(value: AppQueueQuotaReceipt) -> AppQueueReceiptView {
    let patch = value.edit.patch;
    AppQueueReceiptView {
        operation_id: value.operation_id,
        request_id: value.request_id,
        app_id: value.app_id,
        edit: AppQueueEditView {
            expected_revision: DecimalU64(value.edit.expected_revision.0),
            patch: AppQueuePatchView {
                capacity: patch.capacity.map(|amount| DecimalU64(amount.0)),
                drop_policy: patch.drop_policy.map(|policy| match policy {
                    RuntimeDropPolicy::Discard => DropPolicy::Discard,
                    RuntimeDropPolicy::Block => DropPolicy::Block,
                }),
                block_duration: patch.block_duration.map(|amount| DecimalU64(amount.0)),
                buffer_enabled: patch.buffer_enabled,
                buffer_capacity: patch.buffer_capacity.map(|amount| DecimalU64(amount.0)),
                buffer_expire_ms: patch.buffer_expire_ms.map(|amount| DecimalU64(amount.0)),
                latest_capacity: patch.latest_capacity.map(|amount| DecimalU64(amount.0)),
                latest_max_bytes: patch.latest_max_bytes.map(|amount| DecimalU64(amount.0)),
                delivery_max_in_flight: patch
                    .delivery_max_in_flight
                    .map(|amount| DecimalU64(amount.0)),
                delivery_max_payload_bytes: patch
                    .delivery_max_payload_bytes
                    .map(|amount| DecimalU64(amount.0)),
                delivery_timeout_ms: patch.delivery_timeout_ms.map(|amount| DecimalU64(amount.0)),
                delivery_retry_ms: patch.delivery_retry_ms.map(|amount| DecimalU64(amount.0)),
                reply_capacity: patch.reply_capacity.map(|amount| DecimalU64(amount.0)),
                reply_max_bytes: patch.reply_max_bytes.map(|amount| DecimalU64(amount.0)),
                reply_max_in_flight: patch.reply_max_in_flight.map(|amount| DecimalU64(amount.0)),
            },
        },
        desired_revision: DecimalU64(value.desired_revision.0),
        phase: match value.phase {
            AppQueueQuotaPhase::DesiredCommitted => AppQueuePhaseView::DesiredCommitted,
            AppQueueQuotaPhase::Applied => AppQueuePhaseView::Applied,
            AppQueueQuotaPhase::SavedDisabled => AppQueuePhaseView::SavedDisabled,
            AppQueueQuotaPhase::ApplyFailed => AppQueuePhaseView::ApplyFailed,
            AppQueueQuotaPhase::AuthorityChanged => AppQueuePhaseView::AuthorityChanged,
            AppQueueQuotaPhase::VerificationPending => AppQueuePhaseView::VerificationPending,
        },
        applied_owner_id: value.applied_owner_id,
        created_at_ms: DecimalU64(value.created_at_ms.0),
        updated_at_ms: DecimalU64(value.updated_at_ms.0),
    }
}

fn valid_scope(app_id: i32, id: Uuid) -> WebResult<()> {
    if app_id <= 0 || id.is_nil() {
        return Err(WebError::BadRequest(
            "Invalid app queue change identity".into(),
        ));
    }
    Ok(())
}
