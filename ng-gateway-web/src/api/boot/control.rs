//! Authenticated operation evidence and explicit physical-authority engineering.

use crate::{
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};
use actix_web::{
    http::{header, Method},
    web, HttpResponse,
};
use chrono::{DateTime, Utc};
use ng_gateway_common::{permission::NGPermChecker, NGAppContext};
use ng_gateway_error::{rbac::RBACError, web::WebError, NGError, WebResult};
use ng_gateway_models::{
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::{
        control::{
            ControlAuthority, ControlCapacity, ControlOperation, ControlRouteBinding,
            ControlVerification,
        },
        control_request::{
            CancelControlRequest, ControlCaller, ControlCapabilities, ControlOperationDetails,
            ControlOperationPage, CreateControlAuthority, ProposeControlRoute,
            ReconcileControlRequest, VerifyControlAuthority,
        },
    },
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    web::WebResponse,
    PermChecker,
};
use ng_gateway_repository::{
    control_authority::ControlAuthorityRepository,
    control_operation::{ControlOperationRepository, ControlOperationSearch},
    get_db_connection,
};
use ng_gateway_sdk::{
    control_binding::PhysicalAuthorityId, control_operation::ControlOperationState,
};
use serde::Deserialize;
use std::{sync::Arc, time::Instant};
use uuid::Uuid;

pub(super) const ROUTER_PREFIX: &str = "/control";

pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/capabilities", web::get().to(capabilities))
        .route("/status", web::get().to(status))
        .route("/operations", web::get().to(list_operations))
        .route("/operations/by-key", web::get().to(find_by_key))
        .route("/operations/{id}", web::get().to(details))
        .route("/operations/{id}/cancel", web::post().to(cancel))
        .route("/operations/{id}/reconcile", web::post().to(reconcile))
        .route("/authorities", web::post().to(create_authority))
        .route("/authorities/{id}", web::get().to(authority))
        .route("/authorities/{id}/verify", web::post().to(verify_authority))
        .route(
            "/authorities/{id}/invalidate",
            web::post().to(invalidate_authority),
        )
        .route("/routes/{device_id}", web::get().to(route))
        .route("/routes/{device_id}", web::put().to(propose_route))
        .route("/routes/{device_id}/verify", web::post().to(verify_route));
}

pub(crate) async fn init_rbac_rules(
    prefix: &str,
    checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    checker
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/operations/{{id}}/cancel"),
            super::point::execution_rule()?,
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/operations"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_scope("control:read")?)
                .or(super::point::execution_rule()?)
                .or(super::action::execution_rule()?),
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/operations/by-key"),
            super::point::execution_rule()?
                .or(super::action::execution_rule()?)
                .or(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?)
                .or(has_scope("control:read")?),
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/status"),
            super::point::execution_rule()?
                .or(super::action::execution_rule()?)
                .or(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?)
                .or(has_scope("control:read")?)
                .or(has_scope("control:engineer")?)
                .or(has_scope("control:reconcile")?),
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/capabilities"),
            super::point::execution_rule()?
                .or(super::action::execution_rule()?)
                .or(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?)
                .or(has_scope("control:read")?)
                .or(has_scope("control:engineer")?)
                .or(has_scope("control:reconcile")?),
        )
        .await?;
    checker
        .register(
            Method::GET,
            format!("{prefix}{ROUTER_PREFIX}/operations/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_scope("control:read")?)
                .or(has_resource_operation(EntityType::Point, Operation::Write)?)
                .or(has_scope("point:write")?)
                .or(has_resource_operation(
                    EntityType::Action,
                    Operation::DoAction,
                )?)
                .or(has_scope("action:write")?),
        )
        .await?;
    checker
        .register(
            Method::POST,
            format!("{prefix}{ROUTER_PREFIX}/operations/{{id}}/reconcile"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("control:reconcile")?),
        )
        .await?;
    for (method, path) in [
        (Method::POST, "/authorities"),
        (Method::GET, "/authorities/{id}"),
        (Method::POST, "/authorities/{id}/verify"),
        (Method::POST, "/authorities/{id}/invalidate"),
        (Method::GET, "/routes/{device_id}"),
        (Method::PUT, "/routes/{device_id}"),
        (Method::POST, "/routes/{device_id}/verify"),
    ] {
        checker
            .register(
                method,
                format!("{prefix}{ROUTER_PREFIX}{path}"),
                has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?.or(has_scope("control:engineer")?),
            )
            .await?;
    }
    Ok(())
}

/// Build authority from authenticated claims, never from client-supplied principal fields.
pub(super) fn caller(
    context: RequestContext,
    scope: &str,
    key: String,
    timeout_ms: Option<u64>,
    expected_revision: Option<String>,
    received_at: Instant,
    expected_target: ng_gateway_models::domain::control_request::ControlTargetExpectation,
) -> WebResult<ControlCaller> {
    let user = context.principal.ok_or(WebError::Unauthorized)?;
    Ok(ControlCaller {
        principal: format!("user:{}", user.user_id),
        user: Some(user),
        scope: scope.into(),
        idempotency_key: key,
        timeout_ms,
        expected_configuration_revision: expected_revision
            .as_deref()
            .map(|value| positive_decimal(value, "Revision"))
            .transpose()?,
        received_at,
        expected_target,
    })
}

fn principal(context: RequestContext) -> WebResult<String> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    Ok(format!("user:{}", principal.user_id))
}

fn positive_decimal(value: &str, field: &str) -> WebResult<u64> {
    value
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0 && *number <= i64::MAX as u64 && number.to_string() == value)
        .ok_or_else(|| {
            WebError::BadRequest(format!(
                "{field} must be a canonical positive decimal string"
            ))
        })
}

async fn capacity() -> WebResult<ControlCapacity> {
    let context = NGAppContext::instance().await;
    Ok(ControlCapacity::from(&context.settings()?.general.control))
}

async fn details(
    path: web::Path<Uuid>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<ControlOperationDetails>> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let mut details = state
        .gateway
        .control_operation(path.into_inner())
        .await?
        .ok_or_else(|| WebError::NotFound("Control operation".into()))?;
    if details.operation.principal != format!("user:{}", principal.user_id)
        && !may_read_all(principal.clone(), &state, "/control/operations/{id}").await?
    {
        return Err(WebError::NotFound("Control operation".into()));
    }
    details.can_cancel = details.can_cancel
        && details.operation.principal == format!("user:{}", principal.user_id)
        && super::point::execution_rule()
            .map_err(|error| WebError::InternalError(error.to_string()))?
            .check(
                "POST",
                "/control/operations/{id}/cancel",
                ng_gateway_models::rbac::AuthorizationContext {
                    principal: Arc::new(principal),
                    authority: state.gateway.authentication(),
                },
            )
            .await
            .map_err(|error| WebError::InternalError(error.to_string()))?;
    Ok(WebResponse::ok(details))
}

/// Accepted intent never promises an Operate rollback or a remote Cancel confirmation.
async fn cancel(
    path: web::Path<Uuid>,
    context: RequestContext,
    body: web::Json<CancelControlRequest>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let operation = state
        .gateway
        .cancel_control_operation(path.into_inner(), body.into_inner(), principal)
        .await?;
    Ok(HttpResponse::Accepted()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(operation)))
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum OperationAudience {
    Mine,
    All,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OperationListQuery {
    audience: Option<OperationAudience>,
    unresolved_only: Option<bool>,
    state: Option<ControlOperationState>,
    channel_id: Option<i32>,
    device_id: Option<i32>,
    authority_id: Option<PhysicalAuthorityId>,
    from: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    before_sequence: Option<String>,
    limit: Option<u32>,
}

async fn list_operations(
    query: web::Query<OperationListQuery>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<ControlOperationPage>> {
    let query = query.into_inner();
    let limit = query.limit.unwrap_or(25);
    if !(1..=100).contains(&limit)
        || query.unresolved_only.unwrap_or(false) && query.state.is_some()
        || query.channel_id.is_some_and(|id| id <= 0)
        || query.device_id.is_some_and(|id| id <= 0)
        || query
            .from
            .zip(query.until)
            .is_some_and(|(from, until)| from >= until)
    {
        return Err(WebError::BadRequest(
            "Invalid control operation search bounds".into(),
        ));
    }
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let owner = match query.audience.unwrap_or(OperationAudience::Mine) {
        OperationAudience::Mine => Some(format!("user:{}", principal.user_id)),
        OperationAudience::All => {
            if !may_read_all(principal, &state, "/control/operations").await? {
                return Err(WebError::Forbidden(
                    "Cross-operator control discovery requires control:read".into(),
                ));
            }
            None
        }
    };
    let before = query
        .before_sequence
        .as_deref()
        .map(|value| positive_decimal(value, "Cursor sequence").map(|number| number as i64))
        .transpose()?;
    Ok(WebResponse::ok(
        ControlOperationRepository::list(
            &get_db_connection().await?,
            ControlOperationSearch {
                principal: owner.as_deref(),
                unresolved_only: query.unresolved_only.unwrap_or(false),
                state: query.state,
                channel_id: query.channel_id,
                device_id: query.device_id,
                authority_id: query.authority_id,
                from: query.from,
                until: query.until,
                before,
                limit,
            },
        )
        .await
        .map_err(NGError::from)?,
    ))
}

async fn may_read_all(
    principal: ng_gateway_models::authentication::AuthenticatedPrincipal,
    state: &AppState,
    path: &str,
) -> WebResult<bool> {
    has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])
        .map_err(|error| WebError::InternalError(error.to_string()))?
        .or(has_scope("control:read")
            .map_err(|error| WebError::InternalError(error.to_string()))?)
        .check(
            "GET",
            path,
            ng_gateway_models::rbac::AuthorizationContext {
                principal: Arc::new(principal),
                authority: state.gateway.authentication(),
            },
        )
        .await
        .map_err(|error| WebError::InternalError(error.to_string()))
}

async fn reconcile(
    path: web::Path<Uuid>,
    body: web::Json<ReconcileControlRequest>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<ControlOperation>> {
    let body = body.into_inner();
    Ok(WebResponse::ok(
        state
            .gateway
            .reconcile_control(
                path.into_inner(),
                principal(context)?,
                body.expected_fingerprint,
                body.reason,
                body.evidence,
            )
            .await?,
    ))
}

async fn create_authority(
    body: web::Json<CreateControlAuthority>,
    context: RequestContext,
) -> WebResult<WebResponse<ControlAuthority>> {
    let body = body.into_inner();
    let result = ControlAuthorityRepository::create(
        &get_db_connection().await?,
        body.authority_id,
        body.label,
        &principal(context)?,
        &capacity().await?,
    )
    .await
    .map_err(NGError::from)?;
    Ok(WebResponse::ok(result))
}

async fn authority(
    path: web::Path<PhysicalAuthorityId>,
) -> WebResult<WebResponse<ControlAuthority>> {
    Ok(WebResponse::ok(
        ControlAuthorityRepository::get(&get_db_connection().await?, path.into_inner())
            .await
            .map_err(NGError::from)?
            .ok_or_else(|| WebError::NotFound("Physical authority".into()))?,
    ))
}

async fn verify_authority(
    path: web::Path<PhysicalAuthorityId>,
    body: web::Json<VerifyControlAuthority>,
    context: RequestContext,
) -> WebResult<WebResponse<ControlAuthority>> {
    let body = body.into_inner();
    Ok(WebResponse::ok(
        ControlAuthorityRepository::verify(
            &get_db_connection().await?,
            path.into_inner(),
            positive_decimal(&body.expected_revision, "Revision")?,
            ControlVerification {
                principal: principal(context)?,
                reason: body.reason,
                evidence: body.evidence,
            },
            &capacity().await?,
        )
        .await
        .map_err(NGError::from)?,
    ))
}

async fn invalidate_authority(
    path: web::Path<PhysicalAuthorityId>,
    body: web::Json<VerifyControlAuthority>,
    context: RequestContext,
) -> WebResult<WebResponse<ControlAuthority>> {
    let body = body.into_inner();
    Ok(WebResponse::ok(
        ControlAuthorityRepository::invalidate(
            &get_db_connection().await?,
            path.into_inner(),
            positive_decimal(&body.expected_revision, "Revision")?,
            ControlVerification {
                principal: principal(context)?,
                reason: body.reason,
                evidence: body.evidence,
            },
            &capacity().await?,
        )
        .await
        .map_err(NGError::from)?,
    ))
}

async fn route(path: web::Path<i32>) -> WebResult<WebResponse<Option<ControlRouteBinding>>> {
    Ok(WebResponse::ok(
        ControlAuthorityRepository::get_route(&get_db_connection().await?, path.into_inner())
            .await
            .map_err(NGError::from)?,
    ))
}

async fn propose_route(
    path: web::Path<i32>,
    body: web::Json<ProposeControlRoute>,
    context: RequestContext,
) -> WebResult<WebResponse<ControlRouteBinding>> {
    let body = body.into_inner();
    let proposal = ng_gateway_models::domain::control::ControlRouteProposal {
        authority_id: body.authority_id,
        channel_id: body.channel_id,
        device_id: path.into_inner(),
        expected_revision: body
            .expected_revision
            .as_deref()
            .map(|value| positive_decimal(value, "Revision"))
            .transpose()?,
        route_snapshot: body.route_snapshot,
    };
    Ok(WebResponse::ok(
        ControlAuthorityRepository::propose_route(
            &get_db_connection().await?,
            proposal,
            &principal(context)?,
            &body.reason,
            &capacity().await?,
        )
        .await
        .map_err(NGError::from)?,
    ))
}

async fn verify_route(
    path: web::Path<i32>,
    body: web::Json<VerifyControlAuthority>,
    context: RequestContext,
) -> WebResult<WebResponse<ControlRouteBinding>> {
    let body = body.into_inner();
    Ok(WebResponse::ok(
        ControlAuthorityRepository::verify_route(
            &get_db_connection().await?,
            path.into_inner(),
            positive_decimal(&body.expected_revision, "Revision")?,
            ControlVerification {
                principal: principal(context)?,
                reason: body.reason,
                evidence: body.evidence,
            },
            &capacity().await?,
        )
        .await
        .map_err(NGError::from)?,
    ))
}

async fn capabilities(
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<ControlCapabilities>> {
    let context = ng_gateway_models::rbac::AuthorizationContext {
        principal: Arc::new(context.principal.ok_or(WebError::Unauthorized)?),
        authority: state.gateway.authentication(),
    };
    let evaluate = |rule: Result<Box<dyn PermRule>, RBACError>| {
        let context = context.clone();
        async move {
            rule.map_err(|error| WebError::InternalError(error.to_string()))?
                .check("GET", "/control/capabilities", context)
                .await
                .map_err(|error| WebError::InternalError(error.to_string()))
        }
    };
    Ok(WebResponse::ok(ControlCapabilities {
        can_write_point: evaluate(super::point::execution_rule()).await?,
        can_execute_action: evaluate(super::action::execution_rule()).await?,
        can_read_all: evaluate(
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])
                .and_then(|rule| Ok(rule.or(has_scope("control:read")?))),
        )
        .await?,
        can_reconcile: evaluate(
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])
                .and_then(|rule| Ok(rule.or(has_scope("control:reconcile")?))),
        )
        .await?,
        can_engineer: evaluate(
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])
                .and_then(|rule| Ok(rule.or(has_scope("control:engineer")?))),
        )
        .await?,
    }))
}

async fn status(
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<ng_gateway_models::domain::control_request::ControlServiceStatus>> {
    Ok(WebResponse::ok(state.gateway.control_status()))
}

async fn find_by_key(
    query: web::Query<ng_gateway_models::domain::control_request::ControlIdentityQuery>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<Option<ControlOperationDetails>>> {
    Ok(WebResponse::ok(
        state
            .gateway
            .find_control_operation(principal(context)?, query.into_inner().idempotency_key)
            .await?,
    ))
}
