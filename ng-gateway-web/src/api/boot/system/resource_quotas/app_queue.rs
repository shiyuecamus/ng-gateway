//! Application queue review over the original SQLite and runtime owners.

use super::{changes, configure_permission, read_permission};
use crate::{
    api::boot::app,
    extractors::ValidatedPath,
    ingress::{input_error, RequestArrival, RequestJson},
    middleware::RequestContext,
    AppState,
};
use actix_web::web;
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::{
    authentication::{AuthenticatedPrincipal, Permission},
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::{
        common::PathId,
        configuration::ConfigurationState,
        resource_quota::{
            northward_app_queue::{
                AppQueueQuotaCatalog, AppQueueQuotaChangeRequest, AppQueueQuotaChangeStatus,
                AppQueueQuotaEdit, AppQueueQuotaPreview,
            },
            QuotaPublicationGrant,
        },
    },
    enums::common::EntityType,
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::{app::AppRepository, app_queue_quota::AppQueueQuotaRecord};
use sea_orm::DatabaseConnection;
use std::sync::Arc;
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
    state: &AppState,
    principal: &AuthenticatedPrincipal,
) -> WebResult<QuotaPublicationGrant> {
    let permission = Permission::All(vec![
        read_permission(),
        configure_permission(),
        app::read_permission(),
        app::create_permission(),
        scope_activation_permission(),
    ]);
    changes::current_grant(
        state.gateway.authentication().as_ref(),
        principal,
        &permission,
    )
    .await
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
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<AppQueueQuotaCatalog>> {
    if path.id <= 0 {
        return Err(WebError::BadRequest("App ID must be positive".into()));
    }
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let authority = state.gateway.authentication();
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
    let db = ng_gateway_repository::get_db_connection().await?;
    let source = AppRepository::queue_quota(&db, path.id)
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
    input: RequestJson<AppQueueQuotaEdit>,
    arrival: RequestArrival,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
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
                state.gateway.authentication().as_ref(),
                &principal,
                &preview_permission(),
            )
            .await?;
            witness.check().map_err(input_error)?;
            let db = ng_gateway_repository::get_db_connection().await?;
            let current = AppRepository::queue_quota(&db, app_id)
                .await?
                .ok_or_else(|| WebError::NotFound(EntityType::App.to_string()))?;
            let runtime = state.gateway.northward_app_queue_quota(app_id);
            if runtime
                .as_ref()
                .is_some_and(|value| value.configuration_revision.0 > current.desired_revision.0)
            {
                return Err(WebError::Conflict(
                    "The app advanced while preparing the preview".into(),
                ));
            }
            grant.check()?;
            Ok(WebResponse::ok(current.preview(edit, runtime)?))
        })
        .await
}

/// Commit one scoped edit through the original bounded app configuration worker.
pub(super) async fn change(
    path: ValidatedPath<PathId>,
    input: RequestJson<AppQueueQuotaChangeRequest>,
    arrival: RequestArrival,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<AppQueueQuotaChangeStatus>>> {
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
                state.gateway.authentication().as_ref(),
                &principal,
                &change_permission(),
            )
            .await?;
            let request_id = request.request_id;
            state
                .gateway
                .change_app_queue_quota(app_id, principal.user_id, witness.map(|()| request), grant)
                .await
                .into_parts()
                .value?;
            let _grant = changes::current_grant(
                state.gateway.authentication().as_ref(),
                &principal,
                &read_receipt_permission(),
            )
            .await?;
            let db = ng_gateway_repository::get_db_connection().await?;
            let record =
                AppQueueQuotaRecord::by_request(&db, app_id, principal.user_id, request_id)
                    .await?
                    .ok_or(WebError::ServiceUnavailable)?;
            Ok(WebResponse::ok(read_status(&state, &db, record).await?))
        })
        .await
}

/// Find the original request after an HTTP result was lost.
pub(super) async fn by_request(
    path: web::Path<(i32, Uuid)>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<Option<AppQueueQuotaChangeStatus>>> {
    let (app_id, request_id) = path.into_inner();
    valid_scope(app_id, request_id)?;
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let db = ng_gateway_repository::get_db_connection().await?;
    let status =
        match AppQueueQuotaRecord::by_request(&db, app_id, principal.user_id, request_id).await? {
            Some(record) => Some(read_status(&state, &db, record).await?),
            None => None,
        };
    Ok(WebResponse::ok(status))
}

/// Read a known operation in its original app and caller namespace.
pub(super) async fn status(
    path: web::Path<(i32, Uuid)>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<AppQueueQuotaChangeStatus>> {
    let (app_id, operation_id) = path.into_inner();
    valid_scope(app_id, operation_id)?;
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let db = ng_gateway_repository::get_db_connection().await?;
    let record = AppQueueQuotaRecord::by_operation(&db, app_id, principal.user_id, operation_id)
        .await?
        .ok_or_else(|| WebError::NotFound("App queue change".into()))?;
    Ok(WebResponse::ok(read_status(&state, &db, record).await?))
}

async fn read_status(
    state: &AppState,
    db: &DatabaseConnection,
    record: AppQueueQuotaRecord,
) -> WebResult<AppQueueQuotaChangeStatus> {
    let receipt = record.receipt();
    let desired = record.desired();
    let running = AppRepository::queue_quota(db, receipt.app_id)
        .await?
        .filter(|source| {
            source.enabled
                && source.state == ConfigurationState::Active
                && source.desired_revision == receipt.desired_revision
                && source.applied_revision == Some(receipt.desired_revision)
                && source.policy == desired
        })
        .and_then(|source| {
            state.gateway.northward_app_queue_policy_witness(
                source.app_id,
                receipt.desired_revision,
                desired,
            )
        });
    Ok(AppQueueQuotaChangeStatus { receipt, running })
}

fn valid_scope(app_id: i32, id: Uuid) -> WebResult<()> {
    if app_id <= 0 || id.is_nil() {
        return Err(WebError::BadRequest(
            "Invalid app queue change identity".into(),
        ));
    }
    Ok(())
}
